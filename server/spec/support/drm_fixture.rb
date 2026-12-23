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

  ENCRYPT_STANDARD = "<< /Filter /Standard /V 1 /R 2 /O (x) /U (y) /P -4 >>".freeze
  ENCRYPT_OTHER = "<< /Filter /Adobe.PubSec /V 4 /SubFilter /adbe.pkcs7.s5 >>".freeze

  # A hand-written minimal PDF with a classic xref table; encrypted: true
  # adds an /Encrypt entry pointing at object 4, a non-Standard handler
  # dictionary (never real key material); standard: true makes it the
  # Standard (password) handler instead. Shape knobs:
  #   startxref:          overrides the pointer
  #   encrypt_dictionary: the text of object 4 (e.g. one without /Filter)
  #   encrypt_reference:  the /Encrypt value in the trailer ("4 0 R", or a
  #                       direct dictionary, or a reference to nothing)
  #   padding:            bytes of comment before AND after object 4, so it
  #                       lies outside the head and tail read windows
  #   entry_eol:          how xref entries end (" \n", "\r\n", "\r" (19-byte
  #                       entries, as some old producers wrote), " \r")
  #   free_entries:       extra free xref entries (a long table, so the
  #                       trailer sits far from startxref)
  #   junk_after:         bytes of junk after %%EOF
  #   junk_before:        bytes before "%PDF-" (offsets count from there)
  def pdf(encrypted: false, standard: false, startxref: nil, encrypt_dictionary: nil, encrypt_reference: nil,
          padding: 0, entry_eol: " \n", free_entries: 0, junk_after: 0, junk_before: "")
    body = +"%PDF-1.4\n"
    offsets = []
    dictionary = encrypt_dictionary || (standard ? ENCRYPT_STANDARD : (encrypted ? ENCRYPT_OTHER : "<< >>"))
    objects = [
      "<< /Type /Catalog /Pages 2 0 R >>",
      "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
      "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources << >> >>",
      dictionary
    ]
    objects.each_with_index do |object, index|
      body << "%#{"p" * padding}\n" if index == 3 && padding.positive?
      offsets << body.bytesize
      body << "#{index + 1} 0 obj\n#{object}\nendobj\n"
    end
    body << "%#{"p" * padding}\n" if padding.positive?
    count = objects.size + 1 + free_entries
    xref = body.bytesize
    body << "xref\n0 #{count}\n0000000000 65535 f#{entry_eol}"
    offsets.each { |offset| body << format("%010d 00000 n", offset) << entry_eol }
    free_entries.times { body << "0000000000 00001 f" << entry_eol }
    reference = encrypt_reference || ("4 0 R" if encrypted || standard)
    body << "trailer\n<< /Size #{count} /Root 1 0 R#{" /Encrypt #{reference}" if reference} >>\n"
    body << "startxref\n#{startxref || xref}\n%%EOF\n"
    body << ("J" * junk_after) if junk_after.positive?
    junk_before.b + body
  end

  # `pdf(encrypted: true)` followed by an incremental update revision (a new
  # object 5, a new xref section with /Prev). The update's trailer repeats
  # /Encrypt unless update_encrypt: false (then the CURRENT revision has no
  # /Encrypt, though the first one had).
  def pdf_incremental(update_encrypt: true, standard: true, **options)
    body = pdf(encrypted: true, standard: standard, **options)
    previous = body.scan(/startxref\n(\d+)/).last.first.to_i
    offset = body.bytesize
    body << "5 0 obj\n<< /Type /Annot >>\nendobj\n"
    xref = body.bytesize
    body << "xref\n5 1\n" << format("%010d 00000 n \n", offset)
    body << "trailer\n<< /Size 6 /Root 1 0 R#{" /Encrypt 4 0 R" if update_encrypt} /Prev #{previous} >>\n"
    body << "startxref\n#{xref}\n%%EOF\n"
  end

  # A hybrid-reference file: the table marks the Encrypt object (4) free and
  # the /XRefStm xref stream is where its offset is recorded.
  def pdf_hybrid(standard: true, padding: 0)
    body = +"%PDF-1.5\n"
    offsets = []
    [ "<< /Type /Catalog /Pages 2 0 R >>", "<< /Type /Pages /Kids [] /Count 0 >>", "<< >>",
      standard ? ENCRYPT_STANDARD : ENCRYPT_OTHER ].each_with_index do |object, index|
      body << "%#{"p" * padding}\n" if index == 3 && padding.positive?
      offsets << body.bytesize
      body << "#{index + 1} 0 obj\n#{object}\nendobj\n"
    end
    body << "%#{"p" * padding}\n" if padding.positive?
    stream_offset = body.bytesize
    body << xref_stream_object(5, [ [ 1, offsets[3], 0 ] ], size: 6, index: "[4 1]")
    xref = body.bytesize
    body << "xref\n0 5\n0000000000 65535 f \n"
    offsets[0, 3].each { |offset| body << format("%010d 00000 n \n", offset) }
    body << "0000000000 00001 f \n"
    body << "trailer\n<< /Size 6 /Root 1 0 R /Encrypt 4 0 R /XRefStm #{stream_offset} >>\nstartxref\n#{xref}\n%%EOF\n"
  end

  # A PDF whose trailer is an xref stream carrying the dictionary (object 3;
  # the Encrypt dictionary is object 2). compress: Flate with PNG "Up"
  # prediction, as real producers write it. padding: as for #pdf.
  # rewritten_without_encrypt: appends a full rewrite whose xref stream has no
  # /Encrypt (the older encrypted xref stream is still in the file).
  def pdf_xref_stream(encrypted: false, standard: false, compress: false, padding: 0, rewritten_without_encrypt: false,
                      encrypt_dictionary: nil)
    body = +"%PDF-1.5\n1 0 obj\n<< /Type /Catalog >>\nendobj\n"
    catalog = 9
    body << "%#{"p" * padding}\n" if padding.positive?
    dictionary = encrypt_dictionary || (standard ? ENCRYPT_STANDARD : ENCRYPT_OTHER)
    encrypt_offset = body.bytesize
    body << "2 0 obj\n#{dictionary}\nendobj\n"
    body << "%#{"p" * padding}\n" if padding.positive?
    xref = body.bytesize
    entries = [ [ 0, 0, 255 ], [ 1, catalog, 0 ], [ 1, encrypt_offset, 0 ], [ 1, xref, 0 ] ]
    body << xref_stream_object(3, entries, size: 4, compress: compress,
                                           extra: ("/Root 1 0 R /Encrypt 2 0 R" if encrypted || standard).to_s)
    body << "startxref\n#{xref}\n%%EOF\n"
    if rewritten_without_encrypt
      rewrite = body.bytesize
      body << xref_stream_object(4, entries + [ [ 1, rewrite, 0 ] ], size: 5, compress: compress, extra: "/Root 1 0 R")
      body << "startxref\n#{rewrite}\n%%EOF\n"
    end
    body
  end

  # One xref stream object (W [1 4 1], entries as [type, field2, field3]).
  def xref_stream_object(number, entries, size:, index: nil, compress: false, extra: "")
    rows = entries.map { |type, second, third| [ type, second, third ].pack("CNC") }
    data = rows.join
    parameters = +""
    if compress
      previous = "\0".b * 6
      filtered = +"".b
      rows.each do |row|
        filtered << 2.chr << row.bytes.zip(previous.bytes).map { |now, before| (now - before) & 255 }.pack("C*")
        previous = row
      end
      data = Zlib::Deflate.deflate(filtered)
      parameters = "/Filter /FlateDecode /DecodeParms << /Columns 6 /Predictor 12 >>"
    end
    dictionary = "<< /Type /XRef /Size #{size} /W [1 4 1]#{" /Index #{index}" if index} #{parameters} #{extra} /Length #{data.bytesize} >>"
    "#{number} 0 obj\n#{dictionary}\nstream\n".b + data + "\nendstream\nendobj\n".b
  end

  def kfx
    "\xEADRMION\xEE".b + ("\x00".b * 64)
  end
end
