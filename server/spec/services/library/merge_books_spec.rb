require 'rails_helper'

RSpec.describe Library::MergeBooks do
  it "moves non-conflicting formats over and destroys the emptied source" do
    target = create(:book, title: "Dune")
    source = create(:book, title: "Dune")
    create(:book_file, :on_disk, book: target, format: "epub")
    moving = create(:book_file, :on_disk, book: source, format: "azw3", path: "#{SecureRandom.hex(4)}/dune.azw3")

    merged = described_class.call(source, target)

    expect(merged).to eq(%w[azw3])
    expect(target.reload.formats).to contain_exactly("epub", "azw3")
    expect(Book.exists?(source.id)).to be(false)
    expect(File).to exist(moving.reload.absolute_path)
    expect(moving.book_id).to eq(target.id)
  end

  it "hands the source's reading history over to the target" do
    target = create(:book, title: "Dune")
    source = create(:book, title: "Dune")
    create(:book_file, :on_disk, book: source, format: "azw3", path: "#{SecureRandom.hex(4)}/dune.azw3")
    device = create(:device)
    ReadingSample.create!(book: source, device: device, sampled_at: 1.day.ago, progress_percent: 5, source: "kindle")

    described_class.call(source, target)

    expect(Book.exists?(source.id)).to be(false)
    expect(target.reading_samples.pluck(:progress_percent)).to eq([ 5.0 ])
  end

  describe "the key a program sends a book under" do
    let(:target) { create(:book, title: "Dune") }
    let(:source) { create(:book, title: "Dune", import_key: "0f8fad5b-d9cb-469f-a165-70867728950e") }

    before do
      create(:book_file, :on_disk, book: source, format: "epub", path: "#{SecureRandom.hex(4)}/dune.epub")
    end

    it "follows the EPUB to the other book" do
      key = source.import_key

      described_class.call(source, target)

      expect(Book.exists?(source.id)).to be(false)
      expect(target.reload.import_key).to eq(key)
    end

    it "stays with the EPUB when that one cannot move" do
      create(:book_file, :on_disk, book: target, format: "epub")

      described_class.call(source, target)

      expect(source.reload.import_key).to be_present
      expect(target.reload.import_key).to be_nil
    end

    it "never takes the place of the other book's own" do
      own = SecureRandom.uuid
      target.update!(import_key: own)

      described_class.call(source, target)

      expect(target.reload.import_key).to eq(own)
    end
  end

  describe "what a parent said about either book for a child" do
    let(:egon) { create(:user, email_address: "egon@example.com", name: "Egon", child: true) }
    let(:target) { create(:book, title: "Dune", category: "fiction/kids_ya") }
    let(:source) { create(:book, title: "Dune", category: "fiction/kids_ya") }

    before { create(:book_file, :on_disk, book: source, format: "azw3", path: "#{SecureRandom.hex(4)}/dune.azw3") }

    def say(book, allowed) = ChildBook.create!(user: egon, book: book, allowed: allowed)

    def seen = ChildCatalog.books(egon.reload)

    it "a merge keeps a hidden book hidden, whichever of the two was, even where the other was added" do
      say(source, false)
      described_class.call(source, target)
      expect(seen).not_to include(target)

      again = create(:book, title: "Dune")
      create(:book_file, :on_disk, book: again, format: "mobi", path: "#{SecureRandom.hex(4)}/dune.mobi")
      say(again, true)
      described_class.call(again, target)

      expect(Book.exists?(again.id)).to be(false)
      expect(seen).not_to include(target)
    end

    it "hides the target when it was added and the source hidden" do
      say(target, true)
      say(source, false)

      described_class.call(source, target)

      expect(seen).not_to include(target)
    end

    it "keeps an added book added" do
      target.update!(category: nil)
      say(source, true)

      described_class.call(source, target)

      expect(seen).to eq([ target ])
    end
  end

  it "keeps the source book when a conflicting managed file cannot move" do
    target = create(:book, title: "Dune")
    source = create(:book, title: "Dune")
    create(:book_file, :on_disk, book: target, format: "epub")
    create(:book_file, :on_disk, book: source, format: "epub", path: "#{SecureRandom.hex(4)}/dune-2.epub")

    described_class.call(source, target)

    expect(Book.exists?(source.id)).to be(true)
    expect(source.reload.formats).to eq(%w[epub])
  end

  it "drops a conflicting external reference without touching the source file" do
    target = create(:book, title: "Dune")
    source = create(:book, title: "Dune")
    create(:book_file, :on_disk, book: target, format: "epub")
    external = Rails.root.join("tmp", "external-dune-dupe.epub")
    File.write(external, "different epub bytes")
    create(:book_file, book: source, format: "epub", path: external.to_s, source: "scan")

    described_class.call(source, target)

    expect(Book.exists?(source.id)).to be(false) # emptied and removed
    expect(File).to exist(external)              # scan-root file untouched
  ensure
    FileUtils.rm_f(external)
  end

  it "re-points external files without touching the disk" do
    target = create(:book, title: "Dune")
    source = create(:book, title: "Dune")
    external = Rails.root.join("tmp", "external-dune.mobi")
    File.write(external, "mobi bytes")
    file = create(:book_file, book: source, format: "mobi", path: external.to_s, source: "scan")

    described_class.call(source, target)

    expect(file.reload.book_id).to eq(target.id)
    expect(file.path).to eq(external.to_s)
    expect(File).to exist(external)
  ensure
    FileUtils.rm_f(external)
  end

  it "never drops the usable copy in favour of a protected one of the same format" do
    target = create(:book, title: "Dune")
    source = create(:book, title: "Dune")
    create(:book_file, :on_disk, book: target, format: "epub", drm: "adept")
    external = Rails.root.join("tmp", "external-dune-free.epub")
    File.write(external, "drm free epub bytes")
    free = create(:book_file, book: source, format: "epub", path: external.to_s, source: "scan", drm: "none")

    described_class.call(source, target)

    expect(BookFile.exists?(free.id)).to be(true)
    expect(free.reload.book_id).to eq(source.id)
    expect(File).to exist(external)
  ensure
    FileUtils.rm_f(external)
  end

  it "prefers a book with a usable file as the merge target" do
    locked = create(:book, title: "Dune")
    create(:book_file, book: locked, format: "epub", drm: "adept")
    create(:book_file, book: locked, format: "azw3", drm: "mobi")
    free = create(:book, title: "Dune")
    create(:book_file, book: free, format: "epub", drm: "none")

    expect(Library::DuplicateGroups.merge_target([ locked, free ])).to eq(free)
  end
end
