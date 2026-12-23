require "rails_helper"

# Production runs Calibre 6.13.0, development 9.19.0. Failures are classified
# from the tool's stderr alone, so both behave the same.
RSpec.describe Calibre do
  def stub_failure(stderr, stdout: "")
    status = instance_double(Process::Status, success?: false, exitstatus: 1)
    allow(Open3).to receive(:capture3).and_return([ stdout, stderr, status ])
  end

  describe ".run" do
    it "raises UnsupportedInput (permanent) for a format Calibre has no input plugin for" do
      stub_failure(<<~ERR)
        Traceback (most recent call last):
          File "/usr/lib/calibre/calibre/ebooks/conversion/plumber.py", line 961, in __init__
            raise ValueError('No plugin to handle input format: ' + input_fmt)
        ValueError: No plugin to handle input format: kfx
      ERR

      expect { Calibre.run("ebook-convert", "a.kfx", "b.mobi") }.to raise_error(Calibre::UnsupportedInput) { |error|
        expect(error).to be_permanent
        expect(error.message).to include("No plugin to handle input format: kfx")
      }
    end

    it "raises DrmProtected (permanent) when Calibre raises its DRM error" do
      stub_failure("Traceback (most recent call last):\n  ...\ncalibre.ebooks.DRMError: book.azw3\n")

      expect { Calibre.run("ebook-convert", "book.azw3", "b.mobi") }.to raise_error(Calibre::DrmProtected) { |error|
        expect(error).to be_permanent
      }
    end

    it "recognizes the user-facing DRM wording as well" do
      stub_failure("This book is locked by DRM. To learn more about DRM visit https://manual.calibre-ebook.com/drm.html")

      expect { Calibre.run("ebook-convert", "x.mobi", "y.epub") }.to raise_error(Calibre::DrmProtected)
    end

    it "keeps any other failure a plain, non-permanent Error" do
      stub_failure("out of memory")

      expect { Calibre.run("ebook-convert", "x.epub", "y.mobi") }.to raise_error(Calibre::Error) { |error|
        expect(error).not_to be_a(Calibre::UnsupportedInput)
        expect(error).not_to be_a(Calibre::DrmProtected)
        expect(error).not_to be_permanent
      }
    end
  end
end

RSpec.describe ConvertBookJob, "with version-dependent Calibre failures" do
  let(:book) { create(:book) }
  let(:source) { create(:book_file, book: book, format: "epub") }
  let(:conversion) { create(:conversion, book: book, book_file: source, target_format: "azw3") }

  it "records an unsupported input as a permanent failure that automatic entry points never retry" do
    allow(Calibre).to receive(:convert).and_raise(Calibre::UnsupportedInput, "No plugin to handle input format: epub")

    expect { described_class.perform_now(conversion.id) }.not_to raise_error

    expect(conversion.reload).to be_failed
    expect(conversion.error).to include("no input plugin")
    expect(Conversion.failed_before?(source, "azw3")).to be(true)
  end

  it "treats a Calibre DRM verdict like a detected protected file (no failure badge on the shelf)" do
    allow(Calibre).to receive(:convert).and_raise(Calibre::DrmProtected, "DRMError")

    described_class.perform_now(conversion.id)

    expect(conversion.reload).to be_failed
    expect(conversion.error).to eq(Conversion::DRM_REFUSAL)
    expect(book.reload.conversion_failed_without_deliverable?).to be(false)
  end

  it "records Calibre's DRM verdict on the file so Folio keeps its hands off it" do
    allow(Calibre).to receive(:convert).and_raise(Calibre::DrmProtected, "DRMError")

    described_class.perform_now(conversion.id)

    expect(source.reload).to be_drm_protected
    expect(source.drm).to eq("calibre")
    expect(book.reload.kindle_file).to be_nil
  end

  it "is not retried by a forced Convert/Send once Calibre has refused the file for good" do
    allow(Calibre).to receive(:convert).and_raise(Calibre::UnsupportedInput, "No plugin to handle input format: epub")
    mobi = create(:conversion, book: book, book_file: source, target_format: "mobi")
    described_class.perform_now(mobi.id)

    expect { EnsureKindleFormatJob.perform_now(book.id, force: true) }.not_to change(Conversion, :count)
  end

  it "still lets a forced run retry an ordinary failure" do
    conversion.mark_failed!("out of memory")
    allow(Calibre).to receive(:available?).and_return(false)

    expect { EnsureKindleFormatJob.perform_now(book.id, force: true) }.to change(Conversion, :count).by(1)
  end
end
