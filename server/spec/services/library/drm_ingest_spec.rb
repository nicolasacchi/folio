require "rails_helper"

RSpec.describe "DRM detection at ingest and scan" do
  let(:dir) { Pathname.new(Dir.mktmpdir("drm-ingest")) }

  after { FileUtils.rm_rf(dir) }

  before do
    allow(Calibre).to receive(:metadata).and_return({})
    allow(Calibre).to receive(:extract_cover).and_return(false)
  end

  def write(name, content)
    path = dir.join(name)
    File.binwrite(path, content)
    path
  end

  describe Library::Ingest do
    it "records a protected file as such, keeps it, and queues no conversion" do
      path = write("Locked Book -- Ada Author.epub",
                   DrmFixture.epub(encryption: DrmFixture.encryption_xml([ "urn:x" ]), extra: { "META-INF/rights.xml" => "<r/>" }))

      expect { described_class.call(path, original_filename: path.basename.to_s) }
        .not_to have_enqueued_job(EnsureKindleFormatJob)

      file = BookFile.sole
      expect(file).to have_attributes(drm: "adept", drm_checked_at: be_present)
      expect(File.binread(file.absolute_path)).to eq(File.binread(path)) # stored byte for byte
    end

    it "imports a malformed PDF with an absurd startxref instead of failing" do
      path = write("Odd Book -- Ada Author.pdf", DrmFixture.pdf(startxref: "9" * 30))

      expect { described_class.call(path, original_filename: path.basename.to_s) }.not_to raise_error
      expect(BookFile.sole.drm).to eq("none")
    end

    it "records none for a plain file and still queues the Kindle conversion" do
      path = write("Plain Book -- Ada Author.epub", DrmFixture.epub)

      expect { described_class.call(path, original_filename: path.basename.to_s) }
        .to have_enqueued_job(EnsureKindleFormatJob)
      expect(BookFile.sole.drm).to eq("none")
    end
  end

  describe Library::Scan do
    let(:scan_root) { Pathname.new(Dir.mktmpdir("drm-scan")) }

    after { FileUtils.rm_rf(scan_root) }

    it "labels a protected file at import and notes it in the ledger" do
      File.binwrite(scan_root.join("Locked.azw3"), MobiFixture.build(encryption: 2))

      described_class.call(roots: [ scan_root ])

      expect(BookFile.sole.drm).to eq("mobi")
      expect(ImportFile.sole).to have_attributes(status: "imported", message: include("DRM-protected (Kindle)"))
    end

    it "re-inspects a changed file on refresh" do
      path = scan_root.join("Changing.epub")
      File.binwrite(path, DrmFixture.epub)
      described_class.call(roots: [ scan_root ])
      expect(BookFile.sole.drm).to eq("none")

      File.binwrite(path, DrmFixture.epub(encryption: DrmFixture.encryption_xml([ "urn:x" ])))
      File.utime(Time.now + 3600, Time.now + 3600, path)
      described_class.call(roots: [ scan_root ])

      expect(BookFile.sole.reload.drm).to eq("epub_other")
    end
  end
end
