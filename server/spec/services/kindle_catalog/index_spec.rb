require "rails_helper"

RSpec.describe KindleCatalog::Index do
  include ActiveSupport::Testing::TimeHelpers

  let(:memory) { ActiveSupport::Cache::MemoryStore.new }
  let(:household) { KindleCatalog::Audience.new(nil) }

  before { allow(Rails).to receive(:cache).and_return(memory) }

  it "builds counts and digests together" do
    create(:book, author: "Ilse Varga")

    digest = KindleCatalog::Keys.digest("author", "Ilse Varga")

    expect(described_class.authors(household)).to eq("Ilse Varga" => 1)
    expect(described_class.digests(:author, household)).to eq(digest => "Ilse Varga")
  end

  it "answers the digest of an author who appeared after the cache was filled" do
    create(:book, author: "Ilse Varga")
    described_class.authors(household)

    travel 1.minute do
      create(:book, author: "Newly Added")
      digest = KindleCatalog::Keys.digest("author", "Newly Added")

      expect(described_class.name_for(:author, digest, household)).to eq("Newly Added")
      expect(described_class.authors(household)).to include("Newly Added" => 1)
    end
  end

  it "keeps a child's names and counts apart from the household's cached ones, in both directions" do
    child = KindleCatalog::Audience.new(create(:user, child: true))
    create(:book, author: "Ilse Varga", series: "The Tidewater Quartet", category: "fiction/kids_ya")
    create(:book, author: "Vesna Crane", series: "Ledger Trilogy", category: "fiction/crime")
    hidden = KindleCatalog::Keys.digest("author", "Vesna Crane")

    2.times do
      expect(described_class.authors(child)).to eq("Ilse Varga" => 1)
      expect(described_class.series(child)).to eq("The Tidewater Quartet" => 1)
      expect(described_class.category_counts(child)).to eq("fiction/kids_ya" => 1)
      expect(described_class.name_for(:author, hidden, child)).to be_nil

      expect(described_class.authors(household).keys).to contain_exactly("Ilse Varga", "Vesna Crane")
      expect(described_class.category_counts(household)).to eq("fiction/kids_ya" => 1, "fiction/crime" => 1)
      expect(described_class.name_for(:author, hidden, household)).to eq("Vesna Crane")
    end
  end

  it "does not go back to the database for a digest that stays unknown within seconds of a build" do
    create(:book, author: "Ilse Varga")
    described_class.authors(household)

    expect(household).not_to receive(:books)
    expect(described_class.name_for(:author, "0" * 16, household)).to be_nil
  end
end
