# Writes a zip file, as much of one as an EPUB needs: small files with plain
# names. Every entry has the date where the dates of a zip begin.
module Library::Zip
  STORED = 0
  DEFLATED = 8
  # 1 January 1980.
  DATE = 0x21

  module_function

  # entries: [ name, content, :stored or :deflated ], in the order they get.
  def write(path, entries)
    File.open(path, "wb") do |io|
      directory = entries.map { |name, content, how| write_entry(io, name, content.b, how) }.join
      start = io.pos
      io << directory << [ 0x06054b50, 0, 0, entries.size, entries.size, directory.bytesize, start, 0 ].pack("VvvvvVVv")
    end
  end

  # Returns the entry's line in the directory at the end of the file.
  def write_entry(io, name, content, how)
    offset = io.pos
    data = how == :deflated ? deflate(content) : content
    about = [ 20, 0, how == :deflated ? DEFLATED : STORED, 0, DATE, Zlib.crc32(content), data.bytesize, content.bytesize,
              name.bytesize, 0 ].pack("vvvvvVVVvv")
    io << "PK\x03\x04".b << about << name.b << data
    "PK\x01\x02".b << [ 20 ].pack("v") << about << [ 0, 0, 0, 0, offset ].pack("vvvVV") << name.b
  end

  # Without the header and the checksum that a zip has no place for.
  def deflate(content)
    deflater = Zlib::Deflate.new(Zlib::BEST_COMPRESSION, -Zlib::MAX_WBITS)
    deflater.deflate(content, Zlib::FINISH)
  ensure
    deflater&.close
  end
end
