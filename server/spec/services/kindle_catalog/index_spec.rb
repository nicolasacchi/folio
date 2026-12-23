require "rails_helper"

RSpec.describe KindleCatalog::Index do
  include ActiveSupport::Testing::TimeHelpers

  let(:memory) { ActiveSupport::Cache::MemoryStore.new }

  before { allow(Rails).to receive(:cache).and_return(memory) }

  it "builds counts and digests together" do
    create(:book, author: "Ilse Varga")

    digest = KindleCatalog::Keys.digest("author", "Ilse Varga")

    expect(described_class.authors).to eq("Ilse Varga" => 1)
    expect(described_class.digests(:author)).to eq(digest => "Ilse Varga")
  end

  it "answers the digest of an author who appeared after the cache was filled" do
    create(:book, author: "Ilse Varga")
    described_class.authors

    travel 1.minute do
      create(:book, author: "Newly Added")
      digest = KindleCatalog::Keys.digest("author", "Newly Added")

      expect(described_class.name_for(:author, digest)).to eq("Newly Added")
      expect(described_class.authors).to include("Newly Added" => 1)
    end
  end

  it "does not go back to the database for a digest that stays unknown within seconds of a build" do
    create(:book, author: "Ilse Varga")
    described_class.authors

    expect(Book).not_to receive(:where)
    expect(described_class.name_for(:author, "0" * 16)).to be_nil
  end
end
