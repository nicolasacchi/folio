require "rails_helper"

RSpec.describe RefreshReaderPicksJob do
  let(:memory) { ActiveSupport::Cache::MemoryStore.new }
  let(:reader) { create(:user) }

  before { allow(Rails).to receive(:cache).and_return(memory) }

  it "runs on the default queue" do
    expect(described_class.new.queue_name).to eq("default")
  end

  it "leaves the reader's picks in the cache, where the catalog reads them" do
    seed = create(:book)
    pick = create(:book)
    create(:book_file, book: pick, format: "azw3")
    ReaderPosition.create!(book: seed, user: reader, percent: 20.0)
    allow(Library::Embeddings).to receive(:available?).and_return(true)
    allow(Library::Embeddings).to receive(:nearest)
      .with(book: seed, limit: KindleCatalog::Picks::NEIGHBOURS, among: nil).and_return([ [ pick.id, 0.1 ] ])

    described_class.perform_now(reader.id)

    expect(KindleCatalog::Picks.books(KindleCatalog::Audience.new(reader), create(:device))).to eq([ pick ])
  end

  it "does nothing for a user who is gone" do
    expect { described_class.perform_now(0) }.not_to raise_error
    expect(memory.read("kindle_catalog/picks/0")).to be_nil
  end
end
