require "rails_helper"

RSpec.describe ParseSidecarJob do
  include SidecarCapture

  let(:book) { create(:book) }
  let(:device) { create(:device) }
  let(:serena) { create(:user, email_address: "serena@example.com", name: "Serena") }
  let(:file) { kindle_text_file(book) }
  let(:passage) { page_at(120)["exact"] }
  let(:start) { offset_of(novel, 120) }

  def node(type, value) = Library::Krds::Node.new(type: type, value: value, short_empty: false)

  # A sidecar with one highlight, of paragraph 120, and the page there.
  def sidecar
    times = Array.new(2) { node(:int64, Time.utc(2026, 12, 25, 10, 11, 12).to_i * 1000) }
    mark = Library::Krds::Node.new(type: :object, name: "annotation.personal.highlight", short_empty: false,
      children: [ node(:string, start.to_s.b), node(:string, (start + passage.bytesize).to_s.b), *times ])
    page = Library::Krds::Node.new(type: :object, name: "fpr", short_empty: false, children: [ node(:string, start.to_s.b) ])
    Library::Krds.serialize(Library::Krds::Document.new(version: 1, objects: [ page, mark ]))
  end

  def replace_with(text)
    create(:delivery, book: book, device: device) unless book.deliveries.exists?
    Reader::KindleText.keep(file, path: file.absolute_path, sha256: file.sha256)
    MobiFixture.write_with_halves(file.absolute_path, kf8: text)
    file.update!(sha256: Library.sha256(file.absolute_path))
  end

  it "reads percent and words in the version the Kindle still has, not in the one the book got since" do
    state = synced_state(book: book, device: device, user: serena, azw3r: sidecar)
    state.update!(kindle_sha256: file.sha256)
    replace_with(novel(20) + novel(400))

    described_class.perform_now(state.id)

    expect(state.reload.progress_percent).to eq((start * 100.0 / novel.bytesize).round(1))
    expect(Annotation.sole).to have_attributes(content: passage, kindle_sha256: state.kindle_sha256, user: serena)
  end

  it "takes no words for good while nobody says which version the offsets count in" do
    file
    state = synced_state(book: book, device: device, user: serena, azw3r: sidecar)

    described_class.perform_now(state.id)

    expect(state.reload.progress_percent).to eq((start * 100.0 / novel.bytesize).round(1))
    expect(Annotation.sole).to have_attributes(content: nil, kindle_sha256: nil)
  end
end
