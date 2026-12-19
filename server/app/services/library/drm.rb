# Read-only detector for DRM-encrypted ebook files. It only looks at a few
# header bytes of the file (bounded reads, never the whole file) so that
# Folio can label such a file and keep its hands off it: no transcode, no
# conversion, no reader, no delivery. It never decrypts, strips or works
# around anything, and it never raises on malformed input.
#
# detect(path, format) returns one of VALUES:
#   "none"        nothing protective found (also: formats we do not inspect)
#   "mobi"        PalmDB MOBI/AZW/AZW3/PRC whose PalmDOC header carries a
#                 non-zero encryption type
#   "kfx"         the file starts with the DRMION magic
#   "adept"       EPUB with META-INF/encryption.xml (non-font algorithms)
#                 plus META-INF/rights.xml
#   "lcp"         the same, plus META-INF/license.lcpl
#   "epub_other"  the same, neither of the above
#   "pdf"         the trailer / xref stream carries an /Encrypt entry that
#                 is not the Standard password handler
#   "pdf_password" /Encrypt with the Standard security handler: password or
#                 permission encryption, not DRM (NOT treated as protected)
#   "unknown"     a format we understand but whose structure is unreadable,
#                 so no verdict is possible (NOT treated as protected)
module Library
  module Drm
    VALUES = %w[none mobi kfx adept lcp epub_other pdf pdf_password unknown].freeze
    # Verdicts that do not make a file off-limits (nil = not inspected yet).
    NOT_PROTECTED = %w[none unknown pdf_password].freeze

    # Labels for the UI, by stored value ("none" and nil have no label).
    LABELS = {
      "mobi" => "DRM-protected (Kindle)",
      "kfx" => "DRM-protected (Kindle)",
      "adept" => "DRM-protected (Adobe)",
      "lcp" => "DRM-protected (LCP)",
      "pdf" => "DRM-protected (PDF)",
      "pdf_password" => "password-protected PDF (not DRM)",
      "epub_other" => "DRM-protected (unknown scheme)",
      "unknown" => "protection could not be checked"
    }.freeze

    DRMION_MAGIC = "\xEADRMION\xEE".b.freeze
    MOBI_FORMATS = %w[mobi azw azw3 prc].freeze
    PALMDB_TYPES = [ "BOOKMOBI", "TEXtREAd" ].freeze

    # EPUB font obfuscation is not content protection: the IDPF algorithm and
    # the Adobe font-mangling one.
    FONT_OBFUSCATION = %w[http://www.idpf.org/2008/embedding http://ns.adobe.com/pdf/enc#RC].freeze

    ZIP_TAIL_BYTES = 65_557 # EOCD record (22) + maximum comment (65535)
    ZIP_MAX_CENTRAL_DIRECTORY = 8 * 1024 * 1024
    XML_MAX_BYTES = 1024 * 1024

    PDF_WINDOW = 64 * 1024
    PDF_ENCRYPT = %r{/Encrypt(?![A-Za-z0-9_])\s*(?:(\d+)\s+(\d+)\s+R|<<)}n
    PDF_STANDARD_FILTER = %r{/Filter\s*/Standard(?![A-Za-z0-9_#])}n
    PDF_TRAILER_START = /(?:\A|[\r\n])[ \t]*trailer\s*<</n
    PDF_OBJECT_START = /(?:\A|[\r\n])[ \t]*\d+\s+\d+\s+obj\s*<</n
    PDF_DICTIONARY_MAX = 32 * 1024

    module_function

    # nil means "could not read the file" (no verdict, try again later).
    def detect(path, format)
      File.open(path, "rb") do |io|
        return "kfx" if io.read(DRMION_MAGIC.bytesize) == DRMION_MAGIC

        io.rewind
        case format.to_s
        when *MOBI_FORMATS then detect_mobi(io)
        when "epub" then detect_epub(io)
        when "pdf" then detect_pdf(io)
        else "none"
        end
      end
    rescue SystemCallError, IOError
      # Could not read the file at all (permissions, EIO, vanished): that
      # says nothing about its structure, so no verdict - callers leave the
      # row uninspected to be looked at again later.
      nil
    rescue StandardError
      # Includes Zlib::Error and anything a hostile file provokes: the
      # contract is never to raise.
      "unknown"
    end

    def label(value)
      LABELS[value.to_s]
    end

    def protected?(value)
      value.present? && !NOT_PROTECTED.include?(value.to_s)
    end

    # -- MOBI / AZW / AZW3 / PRC ------------------------------------------

    # PalmDB header (78 bytes) -> first record's offset -> the 16-byte
    # PalmDOC header, whose u16 at offset 12 is the encryption type.
    def detect_mobi(io)
      header = io.read(78)
      return "unknown" unless header && header.bytesize == 78 && PALMDB_TYPES.include?(header[60, 8])
      palmdoc_type = header[60, 8]
      return "unknown" if header[76, 2].unpack1("n") < 1

      offset = io.read(4)&.unpack1("N")
      return "unknown" unless offset && offset >= 78 && offset < io.size

      io.seek(offset)
      palmdoc = io.read(16)
      return "unknown" unless palmdoc && palmdoc.bytesize == 16

      # Only a MOBI file has the encryption-type field there; in a plain
      # PalmDoc (TEXtREAd) those bytes are a reading position.
      return "none" unless palmdoc_type == "BOOKMOBI"

      palmdoc[12, 2].unpack1("n").zero? ? "none" : "mobi"
    end

    # -- EPUB --------------------------------------------------------------

    def detect_epub(io)
      entries = zip_entries(io)
      return "unknown" unless entries

      encryption = entries["META-INF/encryption.xml"]
      return "none" unless encryption

      xml, truncated = zip_read(io, encryption)
      return "unknown" unless xml

      algorithms = truncated ? scanned_algorithms(xml) : encryption_algorithms(xml)
      # A prefix of an oversized encryption.xml proves protection when it
      # names a non-font algorithm, but an all-font prefix proves nothing.
      return "unknown" if algorithms.nil? || (truncated && (algorithms - FONT_OBFUSCATION).empty?)
      return "none" if (algorithms - FONT_OBFUSCATION).empty?

      if entries.key?("META-INF/rights.xml")
        "adept"
      elsif entries.key?("META-INF/license.lcpl")
        "lcp"
      else
        "epub_other"
      end
    end

    # The Algorithm of every EncryptionMethod element, or nil when the
    # document is not parseable at all. Nokogiri's default options do not
    # resolve entities or touch the network.
    def encryption_algorithms(xml)
      doc = Nokogiri::XML(xml)
      algorithms = doc.xpath("//*[local-name()='EncryptionMethod']/@Algorithm").map { |attr| attr.value.strip }
      return nil if algorithms.empty? && (doc.root.nil? || doc.errors.any?)

      algorithms
    rescue StandardError
      nil
    end

    # Algorithm values found by pattern in a cut-off XML prefix.
    def scanned_algorithms(xml)
      xml.scan(/Algorithm\s*=\s*(?:"([^"]*)"|'([^']*)')/n).map { |pair| pair.compact.first.to_s.strip }
    end

    # Name => central-directory entry for every file in the zip, read from
    # the end-of-central-directory record (bounded). nil when the structure
    # is unreadable (truncated, not a zip, zip64).
    def zip_entries(io)
      size = io.size
      tail_length = [ size, ZIP_TAIL_BYTES ].min
      return nil if tail_length < 22

      io.seek(size - tail_length)
      tail = io.read(tail_length)
      eocd = tail&.rindex("PK\x05\x06".b)
      return nil unless eocd && eocd + 22 <= tail.bytesize

      count, directory_size, directory_offset = tail[eocd + 10, 12].unpack("vVV")
      return nil if directory_size == 0xFFFFFFFF || directory_offset == 0xFFFFFFFF || count == 0xFFFF
      return nil if directory_size > ZIP_MAX_CENTRAL_DIRECTORY || directory_offset + directory_size > size

      io.seek(directory_offset)
      directory = io.read(directory_size)
      return nil unless directory && directory.bytesize == directory_size

      parse_central_directory(directory, count)
    end

    def parse_central_directory(directory, count)
      entries = {}
      position = 0
      count.times do
        return nil unless directory[position, 4] == "PK\x01\x02".b && position + 46 <= directory.bytesize

        method = directory[position + 10, 2].unpack1("v")
        compressed, uncompressed = directory[position + 20, 8].unpack("VV")
        name_length, extra_length, comment_length = directory[position + 28, 6].unpack("vvv")
        local_offset = directory[position + 42, 4].unpack1("V")
        name = directory[position + 46, name_length]
        return nil unless name && name.bytesize == name_length

        entries[name.force_encoding(Encoding::UTF_8)] =
          { method: method, compressed: compressed, size: uncompressed, offset: local_offset }
        position += 46 + name_length + extra_length + comment_length
      end
      entries
    end

    # [bytes, truncated] of one zip entry: at most XML_MAX_BYTES of its
    # uncompressed content (truncated is true when there was more), or nil.
    def zip_read(io, entry)
      io.seek(entry[:offset])
      local = io.read(30)
      return nil unless local && local.bytesize == 30 && local[0, 4] == "PK\x03\x04".b

      name_length, extra_length = local[26, 4].unpack("vv")
      io.seek(entry[:offset] + 30 + name_length + extra_length)
      wanted = [ entry[:compressed], XML_MAX_BYTES ].min
      data = io.read(wanted)
      return nil unless data && data.bytesize == wanted

      case entry[:method]
      when 0 then [ data, entry[:compressed] > XML_MAX_BYTES ]
      when 8 then inflate(data, complete: entry[:compressed] <= XML_MAX_BYTES)
      end
    end

    def inflate(data, complete:)
      inflater = Zlib::Inflate.new(-Zlib::MAX_WBITS)
      out = +"".b
      # Small input slices keep the output of any one step (and so a
      # decompression bomb) bounded.
      (0...data.bytesize).step(512) do |position|
        out << inflater.inflate(data.byteslice(position, 512))
        return [ out.byteslice(0, XML_MAX_BYTES), true ] if out.bytesize > XML_MAX_BYTES
      end
      inflater.finish if complete
      [ out, !complete ]
    ensure
      inflater&.close
    end

    # -- PDF ---------------------------------------------------------------

    # Looks for /Encrypt in the places a trailer can live: the file tail,
    # the object startxref points at (when inside the file), and the head
    # (linearized files carry the first-page trailer there). Each window is
    # bounded, and only real trailer / xref-stream dictionaries are looked
    # at, at their top level - text that merely mentions /Encrypt is not.
    #
    # An /Encrypt dictionary with the Standard security handler is plain
    # password / permission encryption, not store DRM: it is reported as
    # "pdf_password" (not protected). Any other handler, or one that cannot
    # be located, is "pdf".
    def detect_pdf(io)
      size = io.size
      head = io.read([ size, 1024 ].min)
      return "unknown" unless head&.include?("%PDF-".b)

      windows = [ read_at(io, 0, PDF_WINDOW), read_at(io, [ size - PDF_WINDOW, 0 ].max, PDF_WINDOW) ]
      startxref = windows.last[/startxref\s+(\d+)/n, 1]
      offset = startxref.to_i
      windows << read_at(io, offset, PDF_WINDOW / 4) if startxref && offset < size

      structure_seen = false
      verdicts = []
      windows.each do |window|
        structure_seen ||= window.include?("startxref".b)
        trailer_dictionaries(window).each do |top, start|
          structure_seen = true
          next unless (match = top.match(PDF_ENCRYPT))

          verdicts << pdf_encrypt_verdict(match, window, start, windows)
        end
      end
      return "pdf" if verdicts.include?("pdf")
      return "pdf_password" if verdicts.include?("pdf_password")

      structure_seen ? "none" : "unknown"
    end

    def read_at(io, offset, length)
      io.seek(offset)
      io.read(length) || "".b
    end

    # [top-level text, start] of every classic trailer dictionary and every
    # xref-stream object dictionary in the window.
    def trailer_dictionaries(window)
      found = []
      window.scan(PDF_TRAILER_START) do
        start = Regexp.last_match.end(0) - 2
        top, = pdf_dictionary(window, start)
        found << [ top, start ] if top
      end
      window.scan(PDF_OBJECT_START) do
        start = Regexp.last_match.end(0) - 2
        top, = pdf_dictionary(window, start)
        found << [ top, start ] if top&.match?(%r{/Type\s*/XRef(?![A-Za-z0-9_])}n)
      end
      found
    end

    # The dictionary starting at buffer[start] ("<<"): its top-level text
    # (same length, nested dictionaries, strings and comments blanked out
    # apart from nested "<<" / ">>"), and the end offset. nil when it is not
    # balanced within PDF_DICTIONARY_MAX bytes.
    def pdf_dictionary(buffer, start)
      text = buffer.byteslice(start, PDF_DICTIONARY_MAX)
      top = " ".b * text.bytesize
      depth = 0
      literal = 0
      position = 0
      while position < text.bytesize
        byte = text.getbyte(position)
        if literal.positive?
          if byte == 0x5C
            position += 2
            next
          end
          literal += 1 if byte == 0x28
          literal -= 1 if byte == 0x29
        else
          case byte
          when 0x25 # comment to end of line
            position += 1 until position >= text.bytesize || [ 0x0A, 0x0D ].include?(text.getbyte(position))
            next
          when 0x28 then literal = 1
          when 0x3C
            if text.getbyte(position + 1) == 0x3C
              depth += 1
              top[position, 2] = "<<" if depth == 2
              position += 2
              next
            end
            position = (text.index(">".b, position) || text.bytesize) # hex string
          when 0x3E
            if text.getbyte(position + 1) == 0x3E
              top[position, 2] = ">>" if depth == 2
              depth -= 1
              return [ top, start + position + 2 ] if depth.zero?

              position += 2
              next
            end
          else
            top.setbyte(position, byte) if depth == 1
          end
        end
        position += 1
      end
      nil
    end

    # "pdf_password" for the Standard handler, "pdf" for anything else or
    # when the dictionary cannot be found.
    def pdf_encrypt_verdict(match, window, start, windows)
      filter_text =
        if match[1]
          pdf_object_dictionary(windows, match[1], match[2])
        else
          pdf_dictionary(window, start + match.end(0) - 2)&.first
        end
      filter_text&.match?(PDF_STANDARD_FILTER) ? "pdf_password" : "pdf"
    end

    def pdf_object_dictionary(windows, number, generation)
      header = /(?:\A|[\r\n])[ \t]*#{Integer(number)}\s+#{Integer(generation)}\s+obj\s*<</n
      windows.each do |window|
        found = window.match(header)
        next unless found

        top, = pdf_dictionary(window, found.end(0) - 2)
        return top if top
      end
      nil
    end
  end
end
