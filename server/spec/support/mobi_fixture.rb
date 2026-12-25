# Builds a minimal-but-valid PalmDB/MOBI byte string with the given EXTH
# records, enough for Library::MobiCde to parse (and representative of
# what calibre/ebook-convert emits).
module MobiFixture
  module_function

  # exth: { 113 => "uuid", 501 => "EBOK" }
  # encryption: the PalmDOC header's encryption-type field (0 = none).
  def build(exth: {}, encryption: 0)
    exth_records = exth.map { |type, value| [ type, value.bytesize + 8, value ].pack("NNa*") }.join
    exth_block = "EXTH" + [ exth_block_length(exth_records), exth.size ].pack("NN") + exth_records

    palmdoc_header = [ 0, 0, 0, 0, 0, encryption, 0 ].pack("nnNnnnn")
    mobi_header_length = 24
    mobi_header = "MOBI" + [ mobi_header_length ].pack("N") + ("\x00" * (mobi_header_length - 8))
    record0 = palmdoc_header + mobi_header + exth_block
    record1 = "BOOKCONTENT"

    header = "spec-book".ljust(32, "\x00")            # db name
    header += [ 0, 0 ].pack("nn")                     # attributes, version
    header += [ 0, 0, 0 ].pack("NNN")                 # created, modified, backup
    header += [ 0, 0, 0 ].pack("NNN")                 # modnum, appinfo, sortinfo
    header += "BOOK" + "MOBI"                         # type, creator
    header += [ 0, 0 ].pack("NN")                     # uid seed, next record list
    header += [ 2 ].pack("n")                         # record count

    rec0_offset = header.bytesize + 2 * 8 + 2         # + record entries + 2-byte pad
    rec1_offset = rec0_offset + record0.bytesize
    entries = [ rec0_offset, 0, rec1_offset, 0 ].pack("NNNN")

    header + entries + "\x00\x00" + record0 + record1
  end

  def exth_block_length(records)
    12 + records.bytesize
  end

  # A joint MOBI6+KF8-style file: two MOBI-header records (each with its
  # own EXTH copy), like calibre's --mobi-file-type both output.
  def build_joint(exth: {})
    header_record = mobi_header_record(exth)
    records = [ header_record, "BOOKCONTENT", header_record.dup, "KF8CONTENT" ]

    header = "spec-joint".ljust(32, "\x00")
    header += [ 0, 0 ].pack("nn") + ([ 0 ] * 6).pack("N6")
    header += "BOOK" + "MOBI" + [ 0, 0 ].pack("NN")
    header += [ records.size ].pack("n")

    offset = header.bytesize + records.size * 8 + 2
    entries = +""
    records.each do |record|
      entries << [ offset, 0 ].pack("NN")
      offset += record.bytesize
    end

    header + entries + "\x00\x00" + records.join
  end

  def mobi_header_record(exth)
    exth_records = exth.map { |type, value| [ type, value.bytesize + 8, value ].pack("NNa*") }.join
    exth_block = "EXTH" + [ exth_block_length(exth_records), exth.size ].pack("NN") + exth_records
    mobi_header_length = 24
    ("\x00" * 16) + "MOBI" + [ mobi_header_length ].pack("N") +
      ("\x00" * (mobi_header_length - 8)) + exth_block
  end

  # A MOBI whose record 0 carries a full-length header (first image index
  # at its real offset): records are 0 header, 1 text, 2.. images.
  # cover_offset goes into EXTH 201 (nil = no 201 record at all).
  def build_with_images(images:, cover_offset: 0, exth: {})
    exth = exth.merge(201 => [ cover_offset ].pack("N")) if cover_offset
    exth_records = exth.map { |type, value| [ type, value.bytesize + 8, value ].pack("NNa*") }.join
    exth_block = "EXTH" + [ exth_block_length(exth_records), exth.size ].pack("NN") + exth_records
    mobi_header_length = 232
    mobi_header = ("MOBI" + [ mobi_header_length ].pack("N") + ("\x00" * (mobi_header_length - 8))).b
    mobi_header[108 - 16, 4] = [ 2 ].pack("N") # first image record
    record0 = ([ 0, 0, 0, 0, 0, 0, 0 ].pack("nnNnnnn") + mobi_header + exth_block.b).b
    records = [ record0, "BOOKCONTENT".b ] + images

    header = "spec-images".ljust(32, "\x00")
    header += [ 0, 0 ].pack("nn") + ([ 0 ] * 6).pack("N6")
    header += "BOOK" + "MOBI" + [ 0, 0 ].pack("NN")
    header += [ records.size ].pack("n")
    offset = header.bytesize + records.size * 8 + 2
    entries = +""
    records.each do |record|
      entries << [ offset, 0 ].pack("NN")
      offset += record.bytesize
    end
    header.b + entries.b + "\x00\x00".b + records.join.b
  end

  def write_with_images(path, **kwargs)
    FileUtils.mkdir_p(File.dirname(path))
    File.binwrite(path, build_with_images(**kwargs))
    path
  end

  def write(path, exth: {})
    FileUtils.mkdir_p(File.dirname(path))
    File.binwrite(path, build(exth: exth))
    path
  end

  def write_joint(path, exth: {})
    FileUtils.mkdir_p(File.dirname(path))
    File.binwrite(path, build_joint(exth: exth))
    path
  end

  # A PalmDB/MOBI file with real text records, for Library::Mobi.raw_text
  # specs. `text_records` are the FULL on-disk record bytes (already
  # compressed and/or with trailing entries appended, as needed) — the
  # spec builds those explicitly so it controls exactly what's being
  # exercised; this just assembles the PalmDB container and a MOBI
  # header around them.
  def build_with_text(text_records:, text_length:, **header)
    palm_db([ text_header(text_length: text_length, text_record_count: text_records.size, **header) ] + text_records)
  end

  def write_with_text(path, **kwargs)
    FileUtils.mkdir_p(File.dirname(path))
    File.binwrite(path, build_with_text(**kwargs))
    path
  end

  # A file whose KF8 half holds the markup +kf8+ followed by a second flow
  # (+styles+), as calibre makes one: behind the MOBI6 half +mobi6+ in a
  # joint file, or on its own (an AZW3) with +mobi6+ nil. Both texts are
  # stored uncompressed in records of 4096 bytes.
  def build_with_halves(kf8:, mobi6: nil, styles: "p { margin: 0 }")
    raw = kf8.b + styles.b
    kf8_text = raw.scan(/.{1,4096}/mn)
    fdst = "FDST" + [ 12, 2, 0, kf8.bytesize, kf8.bytesize, raw.bytesize ].pack("N6")
    kf8_half = [
      text_header(text_length: raw.bytesize, text_record_count: kf8_text.size, compression: 1, version: 8,
                  fdst: kf8_text.size + 1),
      *kf8_text, fdst
    ]
    return palm_db(kf8_half) unless mobi6

    mobi6_text = mobi6.b.scan(/.{1,4096}/mn)
    boundary = mobi6_text.size + 2 # after the MOBI6 header, its text and the BOUNDARY record
    mobi6_header = text_header(text_length: mobi6.bytesize, text_record_count: mobi6_text.size, compression: 1,
                               exth: { 121 => [ boundary ].pack("N") })
    palm_db([ mobi6_header, *mobi6_text, "BOUNDARY", *kf8_half ])
  end

  def write_with_halves(path, **kwargs)
    FileUtils.mkdir_p(File.dirname(path))
    File.binwrite(path, build_with_halves(**kwargs))
    path
  end

  # Makes the first text of the file one nobody here can read (compressed in the
  # way of dictionaries), with its length still in the header.
  def make_unreadable(path)
    bytes = File.binread(path)
    bytes[bytes[78, 4].unpack1("N"), 2] = [ Library::Mobi::COMPRESSION_HUFF ].pack("n")
    File.binwrite(path, bytes)
  end

  # The header record of a text. Field offsets count from the start of the
  # record: 36 the version, 0xC0 the record that lists a KF8 text's flows
  # (counted from this header), 0xF2 the flags of the trailing entries.
  def text_header(text_length:, text_record_count:, compression: 2, extra_flags: 0, mobi_header_length: 264,
                  version: 6, fdst: nil, exth: {})
    record = [ compression, 0, text_length, text_record_count, 4096, 0, 0 ].pack("nnNnnnn")
    record << "MOBI".b << [ mobi_header_length ].pack("N") << ("\x00".b * (mobi_header_length - 8))
    record[36, 4] = [ version ].pack("N")
    record[0xC0, 8] = [ fdst, 2 ].pack("NN") if fdst
    record[0xF2, 2] = [ extra_flags ].pack("n") if mobi_header_length >= 0xE4
    return record if exth.empty?

    exth_records = exth.map { |type, value| [ type, value.bytesize + 8, value ].pack("NNa*") }.join
    record << "EXTH".b << [ exth_block_length(exth_records), exth.size ].pack("NN") << exth_records
  end

  # The PalmDB container around +records+.
  def palm_db(records)
    header = "spec-text".ljust(32, "\x00").b
    header << [ 0, 0 ].pack("nn") << ([ 0 ] * 6).pack("N6")
    header << "BOOK" << "MOBI" << [ 0, 0 ].pack("NN")
    header << [ records.size ].pack("n")

    offset = header.bytesize + records.size * 8 + 2
    records.each do |record|
      header << [ offset, 0 ].pack("NN")
      offset += record.bytesize
    end
    header << "\x00\x00" << records.map(&:b).join
  end

  # A single-byte backward vint encoding a trailing entry of total size
  # `size` (<= 127), i.e. the vint IS the entire entry (no extra
  # payload) — the minimal case for exercising trailing-entry stripping.
  def trailing_entry(size)
    [ 0x80 | size ].pack("C")
  end
end
