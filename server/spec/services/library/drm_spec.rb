require "rails_helper"

RSpec.describe Library::Drm do
  def detect(content, format)
    Dir.mktmpdir do |dir|
      path = File.join(dir, "file.#{format}")
      File.binwrite(path, content)
      described_class.detect(path, format)
    end
  end

  describe "MOBI / AZW / AZW3 / PRC" do
    %w[mobi azw azw3 prc].each do |format|
      it "reports none when the PalmDOC encryption field is zero (#{format})" do
        expect(detect(MobiFixture.build(encryption: 0), format)).to eq("none")
      end
    end

    it "reports mobi when the encryption field is non-zero" do
      expect(detect(MobiFixture.build(encryption: 2), "azw3")).to eq("mobi")
      expect(detect(MobiFixture.build(encryption: 1), "mobi")).to eq("mobi")
    end

    it "reads the field of a joint MOBI6+KF8 file" do
      expect(detect(MobiFixture.build_joint, "mobi")).to eq("none")
    end

    it "does not read the PalmDoc reading position as an encryption type" do
      %w[0 1234 70000].each do |position|
        file = MobiFixture.build.dup
        file[60, 8] = "TEXtREAd"
        offset = file[78, 4].unpack1("N")
        file[offset + 12, 4] = [ position.to_i ].pack("N")
        expect(detect(file, "prc")).to eq("none"), "position #{position}"
      end
    end

    it "still reads the encryption field of a BOOKMOBI file in the same position" do
      file = MobiFixture.build.dup
      offset = file[78, 4].unpack1("N")
      file[offset + 12, 4] = [ 70_000 ].pack("N")
      expect(detect(file, "mobi")).to eq("mobi")
    end

    it "classifies larger qpdf-built files, encrypted and decrypted again, in every xref layout", :aggregate_failures do
      skip "qpdf not installed" unless system("which qpdf > /dev/null 2>&1")

      Dir.mktmpdir do |dir|
        small = File.join(dir, "small.pdf")
        source = File.join(dir, "source.pdf")
        File.binwrite(small, DrmFixture.pdf)
        pages = Array.new(400) { "1" }.join(",")
        skip "qpdf could not build the source" unless system("qpdf", "--empty", "--pages", small, pages, "--", source,
                                                                out: File::NULL, err: File::NULL)
        [ %w[--object-streams=disable], %w[--object-streams=generate], %w[--linearize],
          %w[--linearize --object-streams=generate] ].each do |flags|
          encrypted = File.join(dir, "enc-#{flags.join}.pdf")
          decrypted = File.join(dir, "dec-#{flags.join}.pdf")
          skip "qpdf could not encrypt" unless system("qpdf", *flags, "--encrypt", "", "owner", "256", "--", source, encrypted,
                                                      out: File::NULL, err: File::NULL)
          expect(described_class.detect(encrypted, "pdf")).to eq("pdf_password"), "encrypted #{flags.join(" ")}"
          next unless system("qpdf", *flags, "--decrypt", encrypted, decrypted, out: File::NULL, err: File::NULL)

          expect(described_class.detect(decrypted, "pdf")).to eq("none"), "decrypted #{flags.join(" ")}"
        end
      end
    end

    it "is unknown for truncated and garbage files, never raising" do
      full = MobiFixture.build(encryption: 2)
      [ "", full[0, 10], full[0, 77], full[0, 80], full[0, 90], "x" * 500, "\x00".b * 500 ].each do |content|
        expect(detect(content, "mobi")).to eq("unknown"), "expected unknown for #{content.bytesize} bytes"
      end
    end
  end

  describe "KFX" do
    it "reports kfx for the DRMION magic" do
      expect(detect(DrmFixture.kfx, "kfx")).to eq("kfx")
    end

    it "reports none for a KFX container without the magic, and for short or garbage files" do
      expect(detect("CONT\x02\x00".b + ("\x00".b * 64), "kfx")).to eq("none")
      expect(detect("", "kfx")).to eq("none")
      expect(detect("\xEADR".b, "kfx")).to eq("none")
      expect(detect("garbage" * 50, "kfx")).to eq("none")
    end
  end

  describe "EPUB" do
    it "reports none for an EPUB without encryption.xml" do
      expect(detect(DrmFixture.epub, "epub")).to eq("none")
    end

    it "reports none when encryption.xml lists only font obfuscation" do
      xml = DrmFixture.encryption_xml(DrmFixture::FONT_ALGORITHMS)
      expect(detect(DrmFixture.epub(encryption: xml), "epub")).to eq("none")
    end

    it "reports none for font obfuscation even when rights.xml is present" do
      xml = DrmFixture.encryption_xml(DrmFixture::FONT_ALGORITHMS)
      epub = DrmFixture.epub(encryption: xml, extra: { "META-INF/rights.xml" => "<rights/>" })
      expect(detect(epub, "epub")).to eq("none")
    end

    it "reports adept when another algorithm and rights.xml are present" do
      xml = DrmFixture.encryption_xml([ "http://www.w3.org/2001/04/xmlenc#aes128-cbc" ])
      epub = DrmFixture.epub(encryption: xml, extra: { "META-INF/rights.xml" => "<rights/>" })
      expect(detect(epub, "epub")).to eq("adept")
    end

    it "reports lcp when another algorithm and license.lcpl are present" do
      xml = DrmFixture.encryption_xml([ "http://www.w3.org/2001/04/xmlenc#aes256-cbc" ])
      epub = DrmFixture.epub(encryption: xml, extra: { "META-INF/license.lcpl" => "{}" })
      expect(detect(epub, "epub")).to eq("lcp")
    end

    it "reports epub_other for another algorithm with neither marker" do
      xml = DrmFixture.encryption_xml([ "urn:example:custom-cipher" ])
      expect(detect(DrmFixture.epub(encryption: xml), "epub")).to eq("epub_other")
    end

    it "treats a font algorithm mixed with another one as protected" do
      xml = DrmFixture.encryption_xml(DrmFixture::FONT_ALGORITHMS + [ "urn:example:custom-cipher" ])
      expect(detect(DrmFixture.epub(encryption: xml), "epub")).to eq("epub_other")
    end

    it "reads deflated entries too" do
      xml = DrmFixture.encryption_xml([ "urn:example:custom-cipher" ])
      expect(detect(DrmFixture.epub(encryption: xml, compress: true), "epub")).to eq("epub_other")
    end

    it "recognises a protected EPUB whose encryption.xml is larger than the read cap" do
      algorithm = "http://www.w3.org/2001/04/xmlenc#aes128-cbc"
      xml = DrmFixture.encryption_xml([ algorithm ] * 6000)
      expect(xml.bytesize).to be > described_class::XML_MAX_BYTES
      epub = DrmFixture.epub(encryption: xml, compress: true, extra: { "META-INF/rights.xml" => "<rights/>" })
      expect(detect(epub, "epub")).to eq("adept")
      stored = DrmFixture.epub(encryption: xml, extra: { "META-INF/license.lcpl" => "{}" })
      expect(detect(stored, "epub")).to eq("lcp")
    end

    it "is unknown, not clean, for an oversized encryption.xml whose prefix lists only fonts" do
      xml = DrmFixture.encryption_xml(DrmFixture::FONT_ALGORITHMS * 5000)
      expect(xml.bytesize).to be > described_class::XML_MAX_BYTES
      expect(detect(DrmFixture.epub(encryption: xml, compress: true), "epub")).to eq("unknown")
    end

    it "handles prefixed namespaces, a zip comment, and an empty encryption.xml" do
      prefixed = '<?xml version="1.0"?><e:encryption xmlns:e="urn:x" xmlns:x="http://www.w3.org/2001/04/xmlenc#">' \
                 '<x:EncryptedData><x:EncryptionMethod Algorithm="urn:example:custom-cipher"/></x:EncryptedData></e:encryption>'
      expect(detect(DrmFixture.epub(encryption: prefixed), "epub")).to eq("epub_other")

      commented = DrmFixture.epub(encryption: DrmFixture.encryption_xml([ "urn:example:custom-cipher" ]))
      commented[-2, 2] = [ 11 ].pack("v")
      expect(detect(commented + "a zip comment", "epub")).to eq("epub_other")

      expect(detect(DrmFixture.epub(encryption: '<encryption xmlns="urn:x"/>'), "epub")).to eq("none")
    end

    it "is unknown when encryption.xml is not XML" do
      expect(detect(DrmFixture.epub(encryption: "\x00not xml at all"), "epub")).to eq("unknown")
    end

    it "is unknown for truncated and garbage files, never raising" do
      full = DrmFixture.epub(encryption: DrmFixture.encryption_xml([ "urn:example:custom-cipher" ]))
      [ "", full[0, 10], full[0, full.bytesize / 2], full[0, full.bytesize - 5], "PK\x05\x06".b, "x" * 5000 ].each do |content|
        expect(detect(content, "epub")).to eq("unknown"), "expected unknown for #{content.bytesize} bytes"
      end
    end

    it "does not follow external entities in encryption.xml" do
      xml = %(<?xml version="1.0"?><!DOCTYPE e [<!ENTITY x SYSTEM "file:///etc/passwd">]><encryption>&x;</encryption>)
      expect(detect(DrmFixture.epub(encryption: xml), "epub")).to eq("none")
    end
  end

  describe "PDF" do
    it "reports none for a PDF without /Encrypt" do
      expect(detect(DrmFixture.pdf, "pdf")).to eq("none")
      expect(detect(DrmFixture.pdf_xref_stream, "pdf")).to eq("none")
    end

    it "reports pdf when the trailer carries /Encrypt" do
      expect(detect(DrmFixture.pdf(encrypted: true), "pdf")).to eq("pdf")
      expect(detect(DrmFixture.pdf_xref_stream(encrypted: true), "pdf")).to eq("pdf")
    end

    it "finds /Encrypt in the tail of a large file" do
      padding = "%padding\n" * 20_000
      pdf = DrmFixture.pdf(encrypted: true).sub("%PDF-1.4\n", "%PDF-1.4\n#{padding}")
      expect(detect(pdf, "pdf")).to eq("pdf")
    end

    it "calls an empty-user-password Standard handler password protection, not DRM" do
      expect(detect(DrmFixture.pdf(encrypted: true, standard: true), "pdf")).to eq("pdf_password")
      expect(described_class.protected?("pdf_password")).to be(false)
    end

    it "does not raise on an oversized startxref" do
      [ "99999999999999999999", (2**63).to_s, "9" * 400 ].each do |pointer|
        expect(detect(DrmFixture.pdf(encrypted: true, startxref: pointer), "pdf")).to eq("pdf")
        expect(detect(DrmFixture.pdf(startxref: pointer), "pdf")).to eq("none")
      end
    end

    it "ignores text that merely mentions a trailer and /Encrypt" do
      mention = "5 0 obj\n<< /Length 80 >>\nstream\n(The file trailer looks like this:) Tj (<< /Size 6 /Encrypt 4 0 R >>) Tj\nendstream\nendobj\n"
      expect(detect(DrmFixture.pdf.sub("xref\n0 5", "#{mention}xref\n0 5"), "pdf")).to eq("none")

      outline = "6 0 obj\n<< /Title (7.5.5 File trailer) /Note (see /Encrypt 3 0 R) >>\nendobj\n"
      expect(detect(DrmFixture.pdf.sub("xref\n0 5", "#{outline}xref\n0 5"), "pdf")).to eq("none")

      expect(detect(DrmFixture.pdf + "% note: trailer << /Encrypt 4 0 R >>\n", "pdf")).to eq("none")

      xref_stream = DrmFixture.pdf_xref_stream.sub("/Type /Catalog", "/Type /Catalog /Note (see /Encrypt 3 0 R)")
      expect(detect(xref_stream, "pdf")).to eq("none")
    end

    it "ignores /Encrypt-looking text outside any trailer" do
      expect(detect(DrmFixture.pdf.sub("%PDF-1.4\n", "%PDF-1.4\n% /Encrypt 4 0 R\n"), "pdf")).to eq("none")
    end

    describe "structures seen in real libraries" do
      # An encrypted file whose Encrypt object lies far from both ends of the
      # file, so only the xref data can locate it.
      it "resolves an indirect /Encrypt far from the head and tail windows (classic table)" do
        expect(detect(DrmFixture.pdf(standard: true, padding: 200_000), "pdf")).to eq("pdf_password")
        expect(detect(DrmFixture.pdf(encrypted: true, padding: 200_000), "pdf")).to eq("pdf")
      end

      it "resolves it through an xref stream, plain and Flate/PNG-predicted" do
        [ false, true ].each do |compress|
          expect(detect(DrmFixture.pdf_xref_stream(standard: true, compress: compress, padding: 200_000), "pdf"))
            .to eq("pdf_password"), "compress #{compress}"
          expect(detect(DrmFixture.pdf_xref_stream(encrypted: true, compress: compress, padding: 200_000), "pdf"))
            .to eq("pdf"), "compress #{compress}"
        end
      end

      it "reads tables whose entries are not the standard 20 bytes" do
        [ "\r", "\r\n", " \r" ].each do |eol|
          expect(detect(DrmFixture.pdf(standard: true, entry_eol: eol, padding: 200_000), "pdf")).to eq("pdf_password"), eol.inspect
        end
      end

      it "finds the trailer of a long table that lies far from startxref, and past junk after %%EOF" do
        pdf = DrmFixture.pdf(standard: true, free_entries: 6000, junk_after: 150_000)
        expect(detect(pdf, "pdf")).to eq("pdf_password")
        expect(detect(DrmFixture.pdf(encrypted: true, free_entries: 6000, junk_after: 150_000), "pdf")).to eq("pdf")
      end

      it "follows /Prev to find the Encrypt object of an earlier revision" do
        expect(detect(DrmFixture.pdf_incremental(padding: 200_000), "pdf")).to eq("pdf_password")
        expect(detect(DrmFixture.pdf_incremental(standard: false, padding: 200_000), "pdf")).to eq("pdf")
      end

      it "treats a file whose current revision has no /Encrypt as not encrypted" do
        expect(detect(DrmFixture.pdf_incremental(standard: false, update_encrypt: false), "pdf")).to eq("none")
        expect(detect(DrmFixture.pdf_xref_stream(encrypted: true, rewritten_without_encrypt: true), "pdf")).to eq("none")
        expect(detect(DrmFixture.pdf_xref_stream(encrypted: true, compress: true, rewritten_without_encrypt: true), "pdf"))
          .to eq("none")
      end

      it "finds an Encrypt object listed only in the /XRefStm stream of a hybrid file" do
        expect(detect(DrmFixture.pdf_hybrid(padding: 200_000), "pdf")).to eq("pdf_password")
        expect(detect(DrmFixture.pdf_hybrid(standard: false, padding: 200_000), "pdf")).to eq("pdf")
      end

      it "counts offsets from the %PDF- marker when there is junk before it" do
        pdf = DrmFixture.pdf(standard: true, padding: 100_000, junk_before: "J" * 500)
        expect(detect(pdf, "pdf")).to eq("pdf_password")
      end

      it "reads a direct /Encrypt dictionary" do
        expect(detect(DrmFixture.pdf(encrypt_reference: DrmFixture::ENCRYPT_STANDARD), "pdf")).to eq("pdf_password")
        expect(detect(DrmFixture.pdf(encrypt_reference: DrmFixture::ENCRYPT_OTHER), "pdf")).to eq("pdf")
      end

      it "never answers pdf when the Encrypt dictionary cannot be established" do
        expect(detect(DrmFixture.pdf(encrypted: true, padding: 200_000, encrypt_reference: "9 0 R"), "pdf")).to eq("unknown")
        expect(detect(DrmFixture.pdf(encrypted: true, encrypt_dictionary: "<< /V 4 >>"), "pdf")).to eq("unknown")
        expect(detect(DrmFixture.pdf(encrypted: true, encrypt_dictionary: "[ 1 2 ]"), "pdf")).to eq("unknown")
        # /Encrypt pointing at a stream object is not an encryption dictionary:
        # concluding "pdf" there would lock an openable file out.
        stream = "<< /Length 4 /Filter /FlateDecode >>\nstream\nabcd\nendstream"
        expect(detect(DrmFixture.pdf(encrypted: true, encrypt_dictionary: stream), "pdf")).to eq("unknown")
        # Names may hex-escape characters: /Stan#64ard is the Standard handler.
        escaped = "<< /Filter /Stan#64ard /V 1 /R 2 /O (x) /U (y) /P -4 >>"
        expect(detect(DrmFixture.pdf(encrypted: true, encrypt_dictionary: escaped), "pdf")).to eq("pdf_password")
        # the xref entry points somewhere that is not that object
        broken = DrmFixture.pdf(standard: true, padding: 200_000)
        broken[broken.index("0000000", broken.index("xref\n0 5") + 20), 10] = "0000000009"
        expect(detect(broken, "pdf")).not_to eq("pdf")
        # no xref stream data to read: undecidable
        stream = DrmFixture.pdf_xref_stream(encrypted: true, padding: 200_000).sub("/W [1 4 1]", "/W [1 4]")
        expect(detect(stream, "pdf")).to eq("unknown")
      end

      it "stays bounded and exception-free on a self-referencing /Prev chain" do
        pdf = DrmFixture.pdf(standard: true, padding: 200_000)
        xref = pdf[/startxref\n(\d+)/, 1]
        looping = pdf.sub("/Encrypt 4 0 R >>", "/Encrypt 7 0 R /Prev #{xref} >>")
        expect(detect(looping, "pdf")).to eq("unknown")
      end
    end

    it "detects a PDF encrypted by qpdf, when qpdf is installed" do
      skip "qpdf not installed" unless system("which qpdf > /dev/null 2>&1")

      Dir.mktmpdir do |dir|
        source = File.join(dir, "in.pdf")
        output = File.join(dir, "out.pdf")
        File.binwrite(source, DrmFixture.pdf)
        skip "qpdf could not encrypt the fixture" unless system("qpdf", "--encrypt", "user", "owner", "256", "--", source, output,
                                                                  out: File::NULL, err: File::NULL)
        expect(described_class.detect(output, "pdf")).to eq("pdf_password") # the Standard handler
      end
    end

    it "classifies qpdf output across key lengths, linearization and object streams" do
      skip "qpdf not installed" unless system("which qpdf > /dev/null 2>&1")

      Dir.mktmpdir do |dir|
        source = File.join(dir, "in.pdf")
        File.binwrite(source, DrmFixture.pdf)
        [ %w[40], %w[128], %w[256], %w[256 --linearize], %w[256 --object-streams=generate] ].each do |bits, *flags|
          output = File.join(dir, "out-#{bits}-#{flags.join}.pdf")
          skip "qpdf could not encrypt the fixture" unless system("qpdf", *flags, "--allow-weak-crypto", "--encrypt", "", "owner", bits, "--",
                                                                    source, output, out: File::NULL, err: File::NULL)
          expect(described_class.detect(output, "pdf")).to eq("pdf_password"), "qpdf #{bits} #{flags.join(" ")}"
        end
      end
    end

    it "is unknown for truncated and garbage files, never raising" do
      pdf = DrmFixture.pdf(encrypted: true)
      [ "", "%PDF-1.4", pdf[0, 40], "x" * 5000, "\x00".b * 100 ].each do |content|
        expect(detect(content, "pdf")).to eq("unknown"), "expected unknown for #{content.bytesize} bytes"
      end
    end
  end

  describe "other formats and I/O" do
    it "reports none for formats it does not inspect" do
      expect(detect("anything", "txt")).to eq("none")
      expect(detect("anything", "cbz")).to eq("none")
    end

    it "gives no verdict (nil) for a file it cannot read, so it is looked at again later" do
      expect(described_class.detect("/nonexistent/file.epub", "epub")).to be_nil
    end

    it "gives no verdict for an unreadable file that exists" do
      Dir.mktmpdir do |dir|
        path = File.join(dir, "locked.epub")
        File.binwrite(path, DrmFixture.epub)
        allow(File).to receive(:open).with(path, "rb").and_raise(Errno::EACCES)
        expect(described_class.detect(path, "epub")).to be_nil
      end
    end

    it "only reads a bounded amount of a large file" do
      Dir.mktmpdir do |dir|
        path = File.join(dir, "big.pdf")
        File.binwrite(path, DrmFixture.pdf)
        File.open(path, "ab") { |io| io.truncate(200 * 1024 * 1024) }
        requested = 0
        allow_any_instance_of(File).to receive(:read).and_wrap_original do |original, *args|
          requested += args.first.to_i
          original.call(*args)
        end
        expect(described_class.detect(path, "pdf")).to eq("none") # the real trailer sits in the head window
        expect(requested).to be < 2 * 1024 * 1024
      end
    end

    it "only reads a bounded amount of a large encrypted EPUB" do
      Dir.mktmpdir do |dir|
        path = File.join(dir, "big.epub")
        xml = DrmFixture.encryption_xml([ "urn:example:custom-cipher" ])
        File.binwrite(path, DrmFixture.epub(encryption: xml, extra: { "META-INF/rights.xml" => "<rights/>" }))
        requested = 0
        allow_any_instance_of(File).to receive(:read).and_wrap_original do |original, *args|
          requested += args.first.to_i
          original.call(*args)
        end
        expect(described_class.detect(path, "epub")).to eq("adept")
        expect(requested).to be < 2 * 1024 * 1024
      end
    end
  end

  describe ".protected? / .label" do
    it "treats nil, none and unknown as not protected" do
      [ nil, "none", "unknown" ].each { |value| expect(described_class.protected?(value)).to be(false) }
      %w[mobi kfx adept lcp epub_other pdf].each { |value| expect(described_class.protected?(value)).to be(true) }
    end

    it "labels each scheme" do
      expect(described_class.label("adept")).to eq("DRM-protected (Adobe)")
      expect(described_class.label("mobi")).to eq("DRM-protected (Kindle)")
      expect(described_class.label("kfx")).to eq("DRM-protected (Kindle)")
      expect(described_class.label("lcp")).to eq("DRM-protected (LCP)")
      expect(described_class.label("pdf")).to eq("DRM-protected (PDF)")
      expect(described_class.label("epub_other")).to eq("DRM-protected (unknown scheme)")
      expect(described_class.label("pdf_password")).to eq("password-protected PDF (not DRM)")
      expect(described_class.label("none")).to be_nil
    end
  end
end
