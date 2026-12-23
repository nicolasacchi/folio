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
#   "pdf"         the current trailer / xref stream carries an /Encrypt
#                 entry naming a handler other than the Standard password one
#   "pdf_password" /Encrypt with the Standard security handler: password or
#                 permission encryption, not DRM (NOT treated as protected)
#   "calibre"     not found by the header checks above, but Calibre itself
#                 refused the file as DRM-protected when asked to convert it
#                 (see BookFile#mark_drm_from_calibre!)
#   "unknown"     a format we understand but whose structure is unreadable,
#                 so no verdict is possible (NOT treated as protected)
module Library
  module Drm
    VALUES = %w[none mobi kfx adept lcp epub_other pdf pdf_password unknown calibre].freeze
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
      "calibre" => "DRM-protected (reported by Calibre)",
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
    PDF_STARTXREF = /startxref\s+(\d+)/n
    PDF_STARTXREF_SCAN = 1024 * 1024 # how far back from the end startxref is looked for
    PDF_XREF_ENTRY = /\A(\d{10}) (\d{5}) ([nf])(?: \r| \n|\r\n|\r|\n)/n
    PDF_STREAM_FILTERS = %w[
      FlateDecode LZWDecode ASCII85Decode ASCIIHexDecode RunLengthDecode
      DCTDecode CCITTFaxDecode JBIG2Decode JPXDecode Crypt Fl LZW A85 AHx RL DCT CCF
    ].freeze
    PDF_MAX_SECTIONS = 64      # xref sections followed per file
    PDF_MAX_SUBSECTIONS = 4096 # subsections walked per classic table
    PDF_XREF_STREAM_MAX = 2 * 1024 * 1024
    PDF_XREF_INFLATED_MAX = 8 * 1024 * 1024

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

    # Decides from the encryption entry of the file's CURRENT trailer, found
    # the way a reader finds it: the last startxref -> the newest xref
    # section (classic table or xref stream) -> its trailer dictionary. A
    # file whose newest trailer has no /Encrypt is not encrypted, whatever
    # an older revision said. An indirect /Encrypt reference is resolved
    # through the xref sections (table, /XRefStm of a hybrid file, then the
    # /Prev chain), with every read bounded; the Encrypt dictionary itself
    # is only looked at for its /Filter name.
    #
    # An /Encrypt dictionary with the Standard security handler is plain
    # password / permission encryption, not store DRM: it is reported as
    # "pdf_password" (not protected). Whether it opens with an empty user
    # password cannot be known without decrypting, so that is not told
    # apart. Any other named handler is "pdf". Anything that cannot be
    # decided (unreadable structure, Encrypt dictionary not locatable) is
    # "unknown", never "pdf".
    def detect_pdf(io)
      size = io.size
      head = io.read([ size, 1024 ].min)
      return "unknown" unless head&.include?("%PDF-".b)

      tail = read_at(io, [ size - PDF_WINDOW, 0 ].max, PDF_WINDOW)
      startxref = tail.scan(PDF_STARTXREF).last&.first
      if startxref.nil? && size > PDF_WINDOW
        # Trailing junk after %%EOF can push the last startxref out of the tail.
        wide = read_at(io, [ size - PDF_STARTXREF_SCAN, 0 ].max, PDF_STARTXREF_SCAN)
        startxref = wide.scan(PDF_STARTXREF).last&.first
      end
      if startxref
        # Some files carry junk before the header; offsets then count from
        # the "%PDF-" marker.
        bases = [ head.index("%PDF-".b), 0 ].uniq
        verdict = pdf_chain_verdict(io, size, startxref.to_i, bases)
        return verdict if verdict
      end

      detect_pdf_by_scanning(io, size, tail)
    end

    # Fallback when the xref chain cannot be followed (damaged or missing
    # startxref / xref data): look at the trailer dictionaries lying in the
    # file's head and tail windows. Only the last trailer of the tail window
    # (or, failing that, of the head window) counts.
    def detect_pdf_by_scanning(io, size, tail)
      windows = [ read_at(io, 0, PDF_WINDOW), tail ]
      structure_seen = windows.any? { |window| window.include?("startxref".b) }
      candidates = windows.reverse.map { |window| [ window, trailer_dictionaries(window) ] }
      window, dictionaries = candidates.find { |_, found| found.any? }
      return structure_seen ? "none" : "unknown" unless dictionaries

      top, start = dictionaries.last
      return "none" unless (match = top.match(PDF_ENCRYPT))

      text =
        if match[1]
          pdf_object_dictionary(windows, match[1], match[2])
        else
          pdf_dictionary(window, start + match.end(0) - 2)&.first
        end
      pdf_filter_verdict(text)
    end

    # nil when the chain cannot be followed from startxref (the caller then
    # falls back to scanning); otherwise a verdict.
    def pdf_chain_verdict(io, size, startxref, bases)
      newest = pdf_section(io, size, startxref, bases)
      return nil unless newest
      return "none" unless (match = newest[:trailer].match(PDF_ENCRYPT))

      text =
        if match[1]
          pdf_resolve_dictionary(io, size, newest, match[1].to_i, bases)
        else
          pdf_dictionary(newest[:raw], match.end(0) - 2)&.first
        end
      pdf_filter_verdict(text)
    rescue StandardError
      nil
    end

    # "pdf_password" for the Standard handler, "pdf" for another named
    # handler, "unknown" when there is no dictionary or no /Filter to go by.
    def pdf_filter_verdict(text)
      return "unknown" unless text

      # Names may spell any character as #xx (/Stan#64ard is /Standard).
      text = text.gsub(/#(\h\h)/) { Regexp.last_match(1).hex.chr }
      return "pdf_password" if text.match?(PDF_STANDARD_FILTER)

      name = text[%r{/Filter\s*/([^\s/<>\[\](){}%]+)}n, 1]
      return "unknown" unless name
      # A stream filter means /Encrypt pointed at a stream, not at an
      # encryption dictionary: nothing to conclude, and "pdf" would lock an
      # openable file out.
      return "unknown" if PDF_STREAM_FILTERS.include?(name)

      "pdf"
    end

    # The top-level text of the dictionary of indirect object `number`,
    # located through the xref sections newest first. nil when it cannot be
    # located.
    def pdf_resolve_dictionary(io, size, newest, number, bases)
      current = newest
      pending = []
      seen = {}
      PDF_MAX_SECTIONS.times do
        result = current[:lookup].call(number)
        return pdf_object_dictionary_at(io, size, result[1], number, bases) if result.is_a?(Array)
        return nil if result == :compressed

        pending = [ current[:xrefstm], current[:prev] ].compact + pending
        current = nil
        until current
          offset, = pending.shift
          return nil unless offset
          next if seen[offset]

          seen[offset] = true
          current = pdf_section(io, size, offset, bases)
        end
      end
      nil
    end

    def pdf_object_dictionary_at(io, size, offset, number, bases)
      bases.each do |base|
        position = offset + base
        next unless position < size

        window = read_at(io, position, PDF_DICTIONARY_MAX + 128)
        header = window.match(/\A\s*(\d+)\s+\d+\s+obj\s*(?=<<)/n)
        next unless header && header[1].to_i == number

        top, = pdf_dictionary(window, header.end(0))
        return top if top
      end
      nil
    end

    # One xref section at `offset` (+ each base): { trailer: top-level text,
    # raw: the trailer dictionary text, lookup: ->(object number) giving
    # [:offset, n] / :compressed / :missing, prev:, xrefstm: (offsets,
    # each [offset]) }. nil when it cannot be parsed.
    def pdf_section(io, size, offset, bases)
      bases.each do |base|
        position = offset + base
        next unless position >= 0 && position < size

        lead = read_at(io, position, 64)
        section =
          if lead.match?(/\A\s*xref(?![A-Za-z])/n)
            pdf_table_section(io, size, position)
          elsif lead.match?(/\A\s*\d+\s+\d+\s+obj/n)
            pdf_stream_section(io, size, position)
          end
        next unless section

        section[:prev] = [ section.delete(:prev_offset) ] if section[:prev_offset]
        section[:xrefstm] = [ section.delete(:xrefstm_offset) ] if section[:xrefstm_offset]
        return section
      end
      nil
    end

    def pdf_trailer_links(top)
      {
        prev_offset: top[%r{/Prev\s+(\d+)}n, 1]&.to_i,
        xrefstm_offset: top[%r{/XRefStm\s+(\d+)}n, 1]&.to_i
      }.compact
    end

    # Classic table: walk the subsection headers by seeking over the fixed
    # width entries until "trailer".
    def pdf_table_section(io, size, position)
      lead = read_at(io, position, 64)
      position += lead.match(/\A\s*xref[ \t\r\n]*/n).end(0)
      subsections = []
      PDF_MAX_SUBSECTIONS.times do
        chunk = read_at(io, position, 128)
        if (keyword = chunk.match(/\A\s*trailer\s*/n))
          window = read_at(io, position + keyword.end(0), PDF_DICTIONARY_MAX)
          return nil unless window.start_with?("<<")

          top, finish = pdf_dictionary(window, 0)
          return nil unless top

          return {
            trailer: top, raw: window.byteslice(0, finish),
            lookup: pdf_table_lookup(io, subsections)
          }.merge(pdf_trailer_links(top))
        end

        header = chunk.match(/\A\s*(\d+)[ \t]+(\d+)[ \t]*(?:\r\n|\r|\n)/n)
        return nil unless header

        first = header[1].to_i
        count = header[2].to_i
        data = position + header.end(0)
        length = 0
        if count.positive?
          entry = read_at(io, data, 24).match(PDF_XREF_ENTRY)
          return nil unless entry

          length = entry.end(0)
          return nil if data + (count * length) > size
        end
        subsections << [ first, count, data, length ]
        position = data + (count * length)
      end
      nil
    end

    def pdf_table_lookup(io, subsections)
      lambda do |number|
        first, count, data, length = subsections.find { |start, n, _, _| number >= start && number < start + n }
        next :missing unless first

        entry = read_at(io, data + ((number - first) * length), length).match(PDF_XREF_ENTRY)
        entry && entry[3] == "n" ? [ :offset, entry[1].to_i ] : :missing
      end
    end

    # Xref stream object: the dictionary and (lazily, on the first lookup)
    # the decoded entries.
    def pdf_stream_section(io, size, position)
      window = read_at(io, position, PDF_DICTIONARY_MAX + 128)
      object = window.match(/\A\s*\d+\s+\d+\s+obj\s*(?=<<)/n)
      return nil unless object

      top, finish = pdf_dictionary(window, object.end(0))
      return nil unless top&.match?(%r{/Type\s*/XRef(?![A-Za-z0-9_])}n)

      raw = window.byteslice(object.end(0), finish - object.end(0))
      keyword = window.byteslice(finish, 32).to_s.match(/\A\s*stream(?:\r\n|\n|\r)/n)
      data_position = keyword && (position + finish + keyword.end(0))
      entries = nil
      lookup = lambda do |number|
        entries = pdf_xref_stream_entries(io, size, data_position, top, raw) || false if entries.nil?
        next :missing unless entries

        pdf_xref_stream_lookup(entries, number)
      end
      { trailer: top, raw: raw, lookup: lookup }.merge(pdf_trailer_links(top))
    end

    # { widths:, index: [[first, count], ...], data: } or nil when the
    # stream cannot be decoded with the bounded means used here.
    def pdf_xref_stream_entries(io, size, data_position, top, raw)
      return nil unless data_position

      widths = top[%r{/W\s*\[\s*(\d+)\s+(\d+)\s+(\d+)\s*\]}n]&.scan(/\d+/)&.map(&:to_i)
      return nil unless widths&.size == 3 && widths.sum.positive? && widths.max <= 8

      index = top[%r{/Index\s*\[([\d\s]*)\]}n, 1]&.scan(/\d+/)&.map(&:to_i)
      index = [ 0, top[%r{/Size\s+(\d+)}n, 1].to_i ] if index.nil?
      return nil if index.size.odd? || index.size > 4096

      data = pdf_stream_bytes(io, size, data_position, top)
      return nil unless data

      data = pdf_unpredict(data, raw)
      data && { widths: widths, index: index.each_slice(2).to_a, data: data }
    end

    # The (inflated) bytes of the stream at data_position, or nil.
    def pdf_stream_bytes(io, size, data_position, top)
      length = top[%r{/Length\s+(\d+)(?!\d|\s+\d+\s+R)}n, 1]&.to_i
      return nil if length && length > PDF_XREF_STREAM_MAX

      data = read_at(io, data_position, length || PDF_XREF_STREAM_MAX)
      unless length
        finish = data.index("endstream".b)
        return nil unless finish

        data = data.byteslice(0, finish).sub(/(?:\r\n|\n|\r)\z/n, "")
      end
      return nil if data.empty? || data_position + data.bytesize > size

      filter = top[%r{/Filter\s*(?:\[\s*)?/([A-Za-z0-9]+)}n, 1]
      return data if filter.nil?
      return nil unless %w[FlateDecode Fl].include?(filter)

      inflate_bounded(data, PDF_XREF_INFLATED_MAX)
    end

    def inflate_bounded(data, limit)
      inflater = Zlib::Inflate.new
      out = +"".b
      (0...data.bytesize).step(4096) do |position|
        out << inflater.inflate(data.byteslice(position, 4096))
        return nil if out.bytesize > limit
      end
      out
    ensure
      inflater&.close
    end

    # Undo the PNG predictor of the xref stream (Predictor 10..15); a plain
    # stream is returned as is, TIFF prediction is not handled.
    def pdf_unpredict(data, raw)
      predictor = raw[%r{/Predictor\s+(\d+)}n, 1].to_i
      return data if predictor <= 1
      return nil unless predictor >= 10

      columns = raw[%r{/Columns\s+(\d+)}n, 1]&.to_i || 1
      return nil unless columns.positive? && columns <= 64

      previous = Array.new(columns, 0)
      out = +"".b
      (data.bytesize / (columns + 1)).times do |row|
        base = row * (columns + 1)
        type = data.getbyte(base)
        current = Array.new(columns, 0)
        columns.times do |i|
          left = i.zero? ? 0 : current[i - 1]
          up = previous[i]
          corner = i.zero? ? 0 : previous[i - 1]
          predicted =
            case type
            when 0 then 0
            when 1 then left
            when 2 then up
            when 3 then (left + up) / 2
            when 4 then paeth(left, up, corner)
            else return nil
            end
          current[i] = (data.getbyte(base + 1 + i) + predicted) & 0xFF
        end
        out << current.pack("C*")
        previous = current
      end
      out
    end

    def paeth(left, up, corner)
      estimate = left + up - corner
      distances = [ (estimate - left).abs, (estimate - up).abs, (estimate - corner).abs ]
      return left if distances[0] <= distances[1] && distances[0] <= distances[2]

      distances[1] <= distances[2] ? up : corner
    end

    def pdf_xref_stream_lookup(entries, number)
      widths = entries[:widths]
      length = widths.sum
      ordinal = 0
      entries[:index].each do |first, count|
        if number >= first && number < first + count
          row = entries[:data].byteslice((ordinal + number - first) * length, length)
          return :missing unless row && row.bytesize == length

          fields = []
          position = 0
          widths.each do |width|
            fields << row.byteslice(position, width).bytes.inject(0) { |value, byte| (value << 8) | byte }
            position += width
          end
          type = widths[0].zero? ? 1 : fields[0]
          return type == 1 ? [ :offset, fields[1] ] : (type == 2 ? :compressed : :missing)
        end
        ordinal += count
      end
      :missing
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

    # Legacy fallback: "N G obj <<" of the object in the scanned windows.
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
