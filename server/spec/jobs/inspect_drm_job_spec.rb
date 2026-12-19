require "rails_helper"

RSpec.describe InspectDrmJob do
  def write_file(format, content)
    file = create(:book_file, :on_disk, format: format)
    File.binwrite(file.absolute_path, content)
    file
  end

  it "inspects rows with drm IS NULL and leaves the rest alone" do
    protected_mobi = write_file("azw3", MobiFixture.build(encryption: 2))
    clean = write_file("epub", DrmFixture.epub)
    done = write_file("epub", DrmFixture.epub(encryption: DrmFixture.encryption_xml([ "urn:x" ])))
    done.update_columns(drm: "none", drm_checked_at: 1.day.ago)

    described_class.perform_now

    expect(protected_mobi.reload.drm).to eq("mobi")
    expect(clean.reload.drm).to eq("none")
    expect(done.reload.drm).to eq("none") # never re-read
  end

  it "does not let one failing row stop the rest" do
    first = write_file("epub", DrmFixture.epub)
    broken = write_file("epub", DrmFixture.epub)
    last = write_file("azw3", MobiFixture.build(encryption: 2))
    allow_any_instance_of(BookFile).to receive(:inspect_drm!).and_wrap_original do |original, *args|
      raise "boom" if original.receiver.id == broken.id

      original.call(*args)
    end

    expect { described_class.perform_now }.not_to raise_error
    expect([ first, broken, last ].map { |f| f.reload.drm }).to eq([ "none", nil, "mobi" ])
  end

  it "survives a PDF with an absurd startxref and inspects the files after it" do
    write_file("pdf", DrmFixture.pdf(startxref: "9" * 30))
    protected_mobi = write_file("azw3", MobiFixture.build(encryption: 2))

    expect { described_class.perform_now }.not_to raise_error
    expect(protected_mobi.reload.drm).to eq("mobi")
  end

  it "leaves a file it cannot read uninspected so a later run retries it" do
    file = write_file("epub", DrmFixture.epub(encryption: DrmFixture.encryption_xml([ "urn:x" ]), extra: { "META-INF/rights.xml" => "<r/>" }))
    allow(File).to receive(:open).and_call_original
    allow(File).to receive(:open).with(file.absolute_path, "rb").and_raise(Errno::EACCES)

    described_class.perform_now
    expect(file.reload).to have_attributes(drm: nil, drm_checked_at: nil)

    allow(File).to receive(:open).with(file.absolute_path, "rb").and_call_original
    described_class.perform_now
    expect(file.reload.drm).to eq("adept")
  end

  it "is idempotent" do
    write_file("pdf", DrmFixture.pdf(encrypted: true))

    described_class.perform_now
    stamp = BookFile.last.drm_checked_at
    described_class.perform_now

    expect(BookFile.last).to have_attributes(drm: "pdf", drm_checked_at: stamp)
  end

  it "leaves a file that is missing on disk uninspected and still terminates" do
    missing = create(:book_file, format: "epub")

    expect { described_class.perform_now }.not_to have_enqueued_job(described_class)
    expect(missing.reload.drm).to be_nil
  end

  it "walks in batches, chaining a job for the next one" do
    files = 3.times.map { write_file("epub", DrmFixture.epub) }

    expect { described_class.perform_now(0, 2) }
      .to have_enqueued_job(described_class).with(files[1].id, 2)
    expect(files.map { |f| f.reload.drm }).to eq([ "none", "none", nil ])
  end
end

RSpec.describe "drm:inspect" do
  # Not Rails.application.load_tasks: loading every task a second time (other
  # rake specs do it too) would double their actions.
  before(:all) do
    require "rake"
    Rake::Task.define_task(:environment) unless Rake::Task.task_defined?(:environment)
    load Rails.root.join("lib/tasks/drm.rake") unless Rake::Task.task_defined?("drm:inspect")
  end

  after do
    Rake::Task["drm:inspect"].reenable
    Rake::Task["drm:report"].reenable if Rake::Task.task_defined?("drm:report")
  end

  it "enqueues the job" do
    expect { Rake::Task["drm:inspect"].invoke }.to have_enqueued_job(InspectDrmJob)
  end

  it "reports the verdicts without writing anything" do
    file = create(:book_file, :on_disk, format: "pdf")
    File.binwrite(file.absolute_path, DrmFixture.pdf(encrypted: true, standard: true))

    expect { Rake::Task["drm:report"].invoke }.to output(/pdf_password\s+1/).to_stdout
    expect(file.reload).to have_attributes(drm: nil, drm_checked_at: nil)
  end
end
