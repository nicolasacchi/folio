# What is in a zip file, by name, with the bytes checked against their
# checksum. Reads the directory at the end, as any reader of a zip does.
module ZipReader
  module_function

  def read(path)
    zip = File.binread(path)
    count, _size, offset = zip.byteslice(-22, 22).unpack("x10vVV")
    count.times.to_h do
      method, crc, size, name_length, local = zip.byteslice(offset, 46).unpack("x10vx4VVx4vx12V")
      name = zip.byteslice(offset + 46, name_length)
      offset += 46 + name_length
      data = zip.byteslice(local + 30 + name_length, size)
      content = method.zero? ? data : Zlib::Inflate.new(-Zlib::MAX_WBITS).inflate(data)
      raise "#{name} is damaged" unless Zlib.crc32(content) == crc

      [ name, content ]
    end
  end
end
