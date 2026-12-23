require "rails_helper"

RSpec.describe BackfillAnnotationReadersJob do
  include SidecarCapture

  let(:kindle) { create(:device) }
  let!(:camus) { create(:book, title: "Lo straniero", author: "Albert Camus") }
  let(:nicola) { create(:user, email_address: "nicola@example.com", name: "Nicola") }
  let(:serena) { create(:user, email_address: "serena@example.com", name: "Serena") }

  # The highlights and notes as they were before annotations had readers:
  # clippings of nobody's, and each reader's sidecar bundle beside them.
  before do
    Library::Clippings.import(kindle, camus_clippings)
    synced_state(book: camus, device: kindle, user: nicola, azw3r: capture("camus_reader1"))
    synced_state(book: camus, device: kindle, user: serena, azw3r: capture("camus_reader2"))
  end

  def readers = Annotation.order(:added_at).map { |row| [ row.content, row.user&.name ] }

  it "gives every highlight and note the reader whose sidecar holds it" do
    expect(described_class.perform_now).to eq(6)

    expect(readers).to eq([
      [ "Ho pensato che era pur sempre una domenica di meno.", "Serena" ],
      [ "Non avevo più niente da fare.", "Serena" ],
      [ "Test note", "Serena" ],
      [ "Oggi la mamma è morta.", "Nicola" ],
      [ "Non è colpa mia.", "Nicola" ],
      [ "Xx", "Nicola" ]
    ])
    expect(Annotation.where(position_start: nil)).to be_empty
  end

  it "changes nothing when it runs a second time" do
    described_class.perform_now
    before = Annotation.order(:id).map(&:attributes)

    expect(described_class.perform_now).to eq(0)
    expect(Annotation.order(:id).map(&:attributes)).to eq(before)
  end

  it "passes over a state whose bundle is gone, and the web reader's write-backs" do
    File.delete(ReadingState.find_by!(user: serena).absolute_path)
    synced_state(book: camus, device: Device.web_reader!, user: serena, azw3r: capture("camus_reader2"))

    expect(described_class.perform_now).to eq(3)

    expect(readers.map(&:last)).to eq([ nil, nil, nil, "Nicola", "Nicola", "Nicola" ])
  end
end
