require "rails_helper"

RSpec.describe BackfillReadingSamplesJob do
  let!(:state) { create(:reading_state, progress_percent: 40.0, last_position: 5000, content_mtime: 2.days.ago) }

  it "creates one initial sample per parsed state and is idempotent" do
    expect { described_class.perform_now }.to change(ReadingSample, :count).by(1)
    expect { described_class.perform_now }.not_to change(ReadingSample, :count)

    expect(ReadingSample.last).to have_attributes(
      book_id: state.book_id, device_id: state.device_id, progress_percent: 40.0, last_position: 5000, source: "kindle"
    )
  end

  it "starts a series for each reader of a book on one Kindle, and none twice" do
    nicola = create(:user, email_address: "nicola@example.com")
    serena = create(:user, email_address: "serena@example.com")
    create(:delivery, book: state.book, device: state.device, owner: nicola)
    create(:reading_state, book: state.book, device: state.device, user: serena, progress_percent: 5.0, last_position: 600)

    expect { described_class.perform_now }.to change(ReadingSample, :count).by(2)
    expect { described_class.perform_now }.not_to change(ReadingSample, :count)

    # Nobody's state counts for the book's owner; hers for her.
    expect(ReadingSample.order(:last_position).pluck(:user_id, :last_position))
      .to eq([ [ serena.id, 600 ], [ nicola.id, 5000 ] ])
  end

  it "skips unparsed states and web-device states" do
    create(:reading_state, progress_percent: nil, last_position: nil)
    create(:reading_state, device: Device.web_reader!, progress_percent: 50.0)

    expect { described_class.perform_now }.to change(ReadingSample, :count).by(1)
  end
end

RSpec.describe ParseSidecarJob, "reading samples" do
  it "appends a sample after parsing, but not for a re-upload of the same content" do
    state = create(:reading_state, content_mtime: 1.hour.ago)
    allow(Library::SidecarProgress).to receive(:parse).and_return(
      Library::SidecarProgress::Result.new(files: [], last_position: 100, annotation_count: 0, source: "krds")
    )
    allow(File).to receive(:exist?).and_call_original
    allow(File).to receive(:exist?).with(state.absolute_path).and_return(true)
    allow(Library::SidecarAnnotations).to receive(:import_bundle)

    expect { described_class.perform_now(state.id) }.to change(ReadingSample, :count).by(1)
    state.update!(content_mtime: 30.minutes.ago)
    expect { described_class.perform_now(state.id) }.not_to change(ReadingSample, :count)
  end
end

RSpec.describe ParseSidecarJob, "percent" do
  let(:book) { create(:book) }
  let(:state) { create(:reading_state, book: book) }

  before do
    FileUtils.mkdir_p(state.absolute_path.dirname)
    File.binwrite(state.absolute_path, "bundle")
    allow(Library::SidecarAnnotations).to receive(:import_bundle)
  end

  def percent_at(position, files)
    allow(Library::SidecarProgress).to receive(:parse).and_return(
      Library::SidecarProgress::Result.new(files: files, last_position: position, annotation_count: 0, source: "krds")
    )
    described_class.perform_now(state.id)
    state.reload.progress_percent
  end

  it "is how far the position is in the text the Kindle opened, not in the other half of the file" do
    kindle_text_file(book, kf8: "k" * 1000, mobi6: "m" * 2000)

    expect(percent_at(340, [ "Book.azw3f" ])).to eq(34.0)
    expect(percent_at(340, [ "Book.mbs" ])).to eq(17.0)
  end

  it "counts in the copy made for the Kindle, not in the file it was made from" do
    file = kindle_text_file(book, kf8: "k" * 4000)
    copy = Library::KindlePrep.root.join("#{book.public_id}.mobi")
    MobiFixture.write_with_halves(copy, kf8: "k" * 1000, mobi6: "m" * 2000)
    file.update!(prepared_path: copy.relative_path_from(Library.base_root).to_s, prepared_source_sha256: file.sha256)

    expect(percent_at(340, [ "Book.azw3f" ])).to eq(34.0)
  end
end

RSpec.describe ParseSidecarJob, "annotations" do
  it "imports annotations from the synced bundle" do
    require "rubygems/package"
    node = Library::Krds::Node.new(
      type: :object, name: "annotation.personal.bookmark", short_empty: false,
      children: [ Library::Krds::Node.new(type: :string, value: "42:0".b, short_empty: false) ]
    )
    bytes = Library::Krds.serialize(Library::Krds::Document.new(version: 1, objects: [ node ]))
    state = create(:reading_state, content_mtime: 1.hour.ago)
    FileUtils.mkdir_p(state.absolute_path.dirname)
    File.open(state.absolute_path, "wb") do |io|
      Zlib::GzipWriter.wrap(io) do |gz|
        Gem::Package::TarWriter.new(gz) { |tar| tar.add_file_simple("b.sdr/b.mbp1", 0o644, bytes.bytesize) { |e| e.write(bytes) } }
      end
    end

    expect { described_class.perform_now(state.id) }.to change(Annotation, :count).by(1)
    expect(Annotation.last).to have_attributes(book_id: state.book_id, source: "sidecar", kind: "bookmark", position_start: 42)
  ensure
    FileUtils.rm_f(state.absolute_path) if state
  end
end
