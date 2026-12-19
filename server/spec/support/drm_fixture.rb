# Tiny synthetic stand-ins for the *headers* Library::Drm inspects — enough
# structure for detection, no real protected content, no content at all.
module DrmFixture
  module_function

  FONT_ALGORITHMS = %w[http://www.idpf.org/2008/embedding http://ns.adobe.com/pdf/enc#RC].freeze

  def encryption_xml(algorithms)
    methods = algorithms.map do |algorithm|
      "<EncryptedData xmlns=\"http://www.w3.org/2001/04/xmlenc#\">" \
        "<EncryptionMethod Algorithm=\"#{algorithm}\"/>" \
        "<CipherData><CipherReference URI=\"OEBPS/x\"/></CipherData></EncryptedData>"
    end
    "<?xml version=\"1.0\"?><encryption xmlns=\"urn:oasis:names:tc:opendocument:xmlns:container\">#{methods.join}</encryption>"
  end

  # extra: { "META-INF/rights.xml" => "<rights/>" }; compress: deflate the
  # entries instead of storing them.
  def epub(encryption: nil, extra: {}, compress: false)
    entries = EpubFixture::ENTRIES.dup
    entries << [ "META-INF/encryption.xml", encryption ] if encryption
    extra.each { |name, content| entries << [ name, content ] }
    zip(entries, compress: compress)
  end

  def zip(entries, compress: false)
    local_parts = []
    central_parts = []
    offset = 0
    entries.each do |name, content|
      crc = Zlib.crc32(content)
      data = content
      method = 0
      if compress
        deflater = Zlib::Deflate.new(Zlib::DEFAULT_COMPRESSION, -Zlib::MAX_WBITS)
        data = deflater.deflate(content, Zlib::FINISH)
        deflater.close
        method = 8
      end
      local = "PK\x03\x04".b + [ 20, 0, method, 0, 0, crc, data.bytesize, content.bytesize, name.bytesize, 0 ].pack("vvvvvVVVvv")
      local_parts << local << name << data
      central_parts << "PK\x01\x02".b +
        [ 20, 20, 0, method, 0, 0, crc, data.bytesize, content.bytesize, name.bytesize, 0, 0, 0, 0, 0, offset ]
          .pack("vvvvvvVVVvvvvvVV") << name
      offset += local.bytesize + name.bytesize + data.bytesize
    end
    directory = central_parts.join
    eocd = "PK\x05\x06".b + [ 0, 0, entries.size, entries.size, directory.bytesize, offset, 0 ].pack("vvvvVVv")
    (local_parts + [ directory, eocd ]).join
  end

  # A hand-written minimal PDF; encrypted: true adds an /Encrypt entry (a
  # reference to an empty dictionary object — never real key material).
  # standard: true makes the Encrypt dictionary the Standard (password)
  # handler instead of a bare dictionary; startxref: overrides the pointer.
  def pdf(encrypted: false, standard: false, startxref: nil)
    body = +"%PDF-1.4\n"
    offsets = []
    objects = [
      "<< /Type /Catalog /Pages 2 0 R >>",
      "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
      "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources << >> >>",
      standard ? "<< /Filter /Standard /V 1 /R 2 /O (x) /U (y) /P -4 >>" : "<< >>"
    ]
    objects.each_with_index do |object, index|
      offsets << body.bytesize
      body << "#{index + 1} 0 obj\n#{object}\nendobj\n"
    end
    xref = body.bytesize
    body << "xref\n0 #{objects.size + 1}\n0000000000 65535 f \n"
    offsets.each { |offset| body << format("%010d 00000 n \n", offset) }
    body << "trailer\n<< /Size #{objects.size + 1} /Root 1 0 R#{" /Encrypt 4 0 R" if encrypted} >>\n"
    body << "startxref\n#{startxref || xref}\n%%EOF\n"
    body
  end

  # A PDF whose trailer is an xref stream carrying the dictionary.
  def pdf_xref_stream(encrypted: false)
    body = +"%PDF-1.5\n1 0 obj\n<< /Type /Catalog >>\nendobj\n"
    xref = body.bytesize
    body << "2 0 obj\n<< /Type /XRef /Size 3 /W [1 2 1] /Root 1 0 R#{" /Encrypt 3 0 R" if encrypted} /Length 0 >>\nstream\n\nendstream\nendobj\n"
    body << "startxref\n#{xref}\n%%EOF\n"
    body
  end

  def kfx
    "\xEADRMION\xEE".b + ("\x00".b * 64)
  end
end
