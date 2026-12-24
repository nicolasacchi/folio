# The text of a MOBI/AZW3 file. Sidecar positions are offsets into a book's
# uncompressed markup, so percent estimates need its length and anchors need
# its bytes, not the file size (which includes images and indexes).
#
# A file holds one text or two. KF8 (MOBI version 8, what an AZW3 is) and
# MOBI6 are different markup of the same book, and a joint file carries both:
# a MOBI6 header in record 0 whose EXTH record 121 names the record where the
# KF8 header starts. The Kindle's reader opens the KF8 half whenever there is
# one, and its positions count in that half. `half:` picks the text:
#
#   :kf8, :mobi6  that half, Unsupported when the file does not have it
#   nil           the half the Kindle opens: KF8 when there is one
#
# A KF8 text is several flows one after the other, the markup first and then
# the style sheets and drawings; only the first, flow 0, is the book's text,
# and raw_text puts it in the order the Kindle counts in (Text#assembled).
#
# Field offsets below count from the start of a half's header record, as in
# the vendored reader's mobi.js.
module Library::Mobi
  # Raised for anything raw_text can't handle: HUFF/CDIC-compressed
  # (dictionary) text, a half the file does not have, or a file that doesn't
  # parse as a PalmDB/MOBI container. Deliberately narrow — callers should
  # treat this as "no text available", not retry.
  class Unsupported < StandardError; end

  COMPRESSION_NONE = 1
  COMPRESSION_PALMDOC = 2
  COMPRESSION_HUFF = 17480

  EXTH_KF8_BOUNDARY = 121

  # The records of the PalmDB container, read from the file one at a time.
  class Records
    def initialize(io)
      header = io.read(78).to_s
      raise Unsupported, "not a MOBI file" unless header.byteslice(60, 8) == "BOOKMOBI"

      count = header.byteslice(76, 2).unpack1("n").to_i
      @io = io
      # Eight bytes per record: its offset, then flags nothing here needs.
      @offsets = io.read(count * 8).to_s.unpack("N*").each_slice(2).map(&:first)
    end

    # nil when the file has no such record.
    def [](index)
      start = @offsets[index]
      return nil unless start

      stop = [ @offsets[index + 1] || @io.size, @io.size ].min
      return nil if stop < start

      @io.seek(start)
      @io.read(stop - start)
    end
  end

  # One half: the header record at +start+ and the text records after it.
  class Text
    VERSION = 36
    FDST_RECORD = 0xC0
    TRAILING_FLAGS = 0xF2
    # The shortest MOBI header (its own length field) that reaches the end of
    # the trailing flags; shorter, older ones have no trailing bytes at all.
    TRAILING_FLAGS_HEADER_LENGTH = 0xE4

    # The end of a section's empty page, and what is stored after it up to
    # the next section (see #assembled).
    SECTION = %r{(</body>\s*</html>\s*)(.*?)(?=<\?xml|<!DOCTYPE|<html|\z)}mn

    def initialize(records, start)
      @records = records
      @start = start
      @header = records[start] || raise(Unsupported, "missing header record")
    end

    def mobi? = @header.byteslice(16, 4) == "MOBI"
    def kf8? = mobi? && uint32(VERSION).to_i >= 8

    # Bytes of the text: flow 0 of a KF8 half, everything of a MOBI6 one.
    def length = @length ||= (first_flow_length if kf8?) || uint32(4)

    # Returns a BINARY-encoded String.
    def read
      raise Unsupported, "not a MOBI file" unless mobi?

      compression = uint16(0)
      raise Unsupported, "HUFF/CDIC compression is unsupported" if compression == COMPRESSION_HUFF
      unless [ COMPRESSION_NONE, COMPRESSION_PALMDOC ].include?(compression)
        raise Unsupported, "unknown PalmDOC compression #{compression.inspect}"
      end

      out = +"".b
      1.upto(uint16(8)) do |index|
        record = @records[@start + index]
        break if record.nil? || out.bytesize >= length

        payload = Library::Mobi.strip_trailing_entries(record, trailing_flags)
        out << (compression == COMPRESSION_PALMDOC ? Library::PalmDoc.decompress(payload) : payload)
      end
      text = out.byteslice(0, length)
      kf8? ? assembled(text) : text
    end

    private

    # A KF8 section is stored as its page with nothing in it, head to
    # "</html>", and then the content that belongs before "</body>". The
    # Kindle counts positions in the page as it is read, with the content in
    # place, so the end of the page moves behind it. As stored, every
    # position would be off by the length of that end: 16 bytes in calibre's
    # files, as measured on a Paperwhite 12's highlights.
    def assembled(text) = text.gsub(SECTION) { "#{$2}#{$1}" }

    # The FDST record lists where each flow starts and ends, flow 0 first;
    # its record number counts from the half's header.
    def first_flow_length
      number = uint32(FDST_RECORD)
      record = number && @records[@start + number]
      return nil unless record&.start_with?("FDST")

      record.byteslice(16, 4)&.unpack1("N")
    end

    def trailing_flags
      @trailing_flags ||= uint32(20).to_i >= TRAILING_FLAGS_HEADER_LENGTH ? uint16(TRAILING_FLAGS).to_i : 0
    end

    def uint16(offset) = @header.byteslice(offset, 2)&.unpack1("n")
    def uint32(offset) = @header.byteslice(offset, 4)&.unpack1("N")
  end

  module_function

  # Uncompressed length of the text in bytes, or nil when the file isn't a
  # MOBI/AZW or has no such half.
  def text_length(path, half: nil)
    with_text(path, half, &:length)
  rescue Unsupported, SystemCallError
    nil
  end

  # The uncompressed text of the half, as a BINARY-encoded String.
  def raw_text(path, half: nil)
    with_text(path, half, &:read)
  end

  def with_text(path, half)
    File.open(path, "rb") do |io|
      records = Records.new(io)
      first = Text.new(records, 0)
      kf8 = first.kf8? ? first : joined_kf8(path, records)
      text = case half
      when :kf8 then kf8
      when :mobi6 then first unless first.kf8?
      when nil then kf8 || first
      else raise ArgumentError, "unknown half #{half.inspect}"
      end
      raise Unsupported, "no #{half} half" unless text

      yield text
    end
  end

  # The KF8 half behind a MOBI6 one, nil when the file is not a joint one.
  def joined_kf8(path, records)
    boundary = Library::MobiCde.exth_records(path)&.dig(EXTH_KF8_BOUNDARY)&.unpack1("N")
    return nil unless boundary && records[boundary]

    text = Text.new(records, boundary)
    text if text.kf8?
  end

  # Strips the variable-length trailing data (multibyte-char
  # continuation bytes and/or indexing metadata) MOBI appends after
  # each text record's compressed/raw payload, per the extra-flags
  # bitfield. Algorithm per the MOBI format notes: each set bit above
  # bit 0 marks one more trailing entry, self-describing its own byte
  # length via a backward variable-width integer; bit 0 (checked last,
  # against what's left after the others are stripped) marks a final
  # multibyte-trailing chunk whose length is just the low 2 bits of
  # the new last byte, +1.
  #
  # `stripped` is clamped to record.bytesize (and the loop stops once it's
  # reached) because a corrupt/truncated record can hand back a decoded vint
  # bigger than what's actually left — e.g. a single trailing byte with the
  # high bit set decodes to 127 on its own, regardless of the record's real
  # size. Without the clamp, the final byteslice's length goes negative,
  # which returns nil (not "the whole record" or an error) and crashes the
  # caller. A clamped record is not a *correct* decode, but it's a bounded,
  # non-crashing best effort, consistent with this module's #raw_text
  # otherwise degrading via Unsupported rather than raising.
  def strip_trailing_entries(record, flags)
    return record if flags.zero?

    stripped = 0
    remaining_flags = flags >> 1
    while remaining_flags.positive? && stripped < record.bytesize
      stripped += trailing_entry_size(record, record.bytesize - stripped) if remaining_flags.odd?
      remaining_flags >>= 1
    end
    stripped = record.bytesize if stripped > record.bytesize

    if flags.odd? && record.bytesize > stripped
      stripped += (record.getbyte(record.bytesize - stripped - 1) & 0x3) + 1
      stripped = record.bytesize if stripped > record.bytesize
    end

    record.byteslice(0, record.bytesize - stripped)
  end

  # Backward variable-width integer: read bytes from the end of
  # `record[0, size]`, low 7 bits per byte, most-significant byte
  # last (i.e. first one hit going backward is least-significant);
  # a set high bit marks that byte as the final (most-significant)
  # one. The decoded value is the trailing entry's *total* on-disk
  # size, including the vint bytes themselves.
  def trailing_entry_size(record, size)
    result = 0
    bit_offset = 0
    consumed = 0

    loop do
      byte = record.getbyte(size - consumed - 1)
      break if byte.nil?

      result |= (byte & 0x7F) << bit_offset
      bit_offset += 7
      consumed += 1
      break if byte & 0x80 != 0 || bit_offset >= 28 || consumed >= size
    end

    result
  end
end
