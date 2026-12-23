require 'rails_helper'

RSpec.describe ReadingState, type: :model do
  let!(:state) { create(:reading_state) }
  let(:book) { state.book }
  let(:device) { state.device }
  let(:nicola) { create(:user, email_address: "nicola@example.com") }
  let(:serena) { create(:user, email_address: "serena@example.com") }

  # A state whose bundle is on disk under the name its row calls for.
  def stored(user:, bytes:, on: device, at: Time.current)
    described_class.new(book: book, device: on, user: user).store!(bytes, content_mtime: at)
  end

  it "allows one state per book and device" do
    duplicate = build(:reading_state, book: state.book, device: state.device)
    expect(duplicate).not_to be_valid
  end

  describe "one state per book, device and reader" do
    it "lets each reader have a state beside nobody's, and no reader two" do
      create(:reading_state, book: book, device: device, user: nicola)

      expect(build(:reading_state, book: book, device: device, user: serena)).to be_valid
      expect(build(:reading_state, book: book, device: device, user: nicola)).not_to be_valid
    end

    it "is refused by the database too, for a reader and for nobody" do
      create(:reading_state, book: book, device: device, user: nicola)

      [ nicola, nil ].each do |user|
        duplicate = build(:reading_state, book: book, device: device, user: user)
        expect { duplicate.save!(validate: false) }.to raise_error(ActiveRecord::RecordNotUnique)
      end
    end
  end

  describe "Book#latest_reading_state" do
    it "is the newest of nobody's states across devices" do
      newer = create(:reading_state, book: book, device: create(:device), content_mtime: state.content_mtime + 1.hour)

      expect(book.latest_reading_state(user: nil)).to eq(newer)
    end

    it "is a reader's own newest, never a newer one of another reader or nobody's" do
      hers = create(:reading_state, book: book, device: device, user: serena, content_mtime: 3.days.ago)
      create(:reading_state, book: book, device: device, user: nicola, content_mtime: 1.minute.ago)

      expect(book.latest_reading_state(user: serena)).to eq(hers)
      expect(book.latest_reading_state(user: create(:user, email_address: "elmer@example.com"))).to be_nil
    end
  end

  describe "#store!" do
    it "keeps each reader's bundle in a file of its own for the same book and device" do
      nobodys = state.store!("nobody's", content_mtime: Time.current)
      his = stored(user: nicola, bytes: "his")
      hers = stored(user: serena, bytes: "hers")

      expect([ nobodys, his, hers ].map { |row| File.binread(row.absolute_path) }).to eq(%w[nobody's his hers])
      expect(his).to have_attributes(size: 3, sha256: Digest::SHA256.hexdigest("his"))
    end

    it "replaces the bundle of the same reader and leaves nothing else behind" do
      his = stored(user: nicola, bytes: "first")
      his.store!("second", content_mtime: Time.current)

      expect(File.binread(his.absolute_path)).to eq("second")
      expect(his.absolute_path.dirname.children).to eq([ his.absolute_path ])
    end
  end

  describe ".for_upload" do
    it "is the reader's own row when they have one" do
      his = stored(user: nicola, bytes: "his")

      expect(described_class.for_upload(book: book, device: device, user: nicola, shared: true)).to eq(his)
    end

    it "hands nobody's row of a shared book, file and all, to the first named reader" do
      state.destroy!
      nobodys = stored(user: nil, bytes: "what was there")
      before = nobodys.absolute_path

      row = described_class.for_upload(book: book, device: device, user: serena, shared: true)

      expect(row).to eq(nobodys)
      expect(row.reload.user).to eq(serena)
      expect(File.binread(row.absolute_path)).to eq("what was there")
      expect(before).not_to exist
    end

    it "starts a new row for the second named reader of a shared book" do
      described_class.for_upload(book: book, device: device, user: serena, shared: true)

      row = described_class.for_upload(book: book, device: device, user: nicola, shared: true)

      expect(row).to be_new_record
      expect(row.user).to eq(nicola)
    end

    it "leaves nobody's row alone in a book that has an owner" do
      row = described_class.for_upload(book: book, device: device, user: serena, shared: false)

      expect(row).to be_new_record
      expect(state.reload.user).to be_nil
    end
  end

  describe "#release!, when the reader is deleted" do
    it "leaves their bookmark on a Kindle behind as nobody's, bundle included" do
      state.destroy!
      his = stored(user: nicola, bytes: "his")

      his.release!

      expect(his.reload.user).to be_nil
      expect(File.binread(his.absolute_path)).to eq("his")
      expect(his.absolute_path).to eq(Library.reading_state_path(book, device))
    end

    it "removes their bookmark and its bundle where the book already has nobody's" do
      state.destroy!
      nobodys = stored(user: nil, bytes: "nobody's")
      his = stored(user: nicola, bytes: "his")
      path = his.absolute_path

      his.release!

      expect(described_class.where(book: book)).to contain_exactly(nobodys)
      expect(path).not_to exist
      expect(File.binread(nobodys.absolute_path)).to eq("nobody's")
    end

    it "removes a position the web reader wrote back for them" do
      written_back = stored(user: nicola, bytes: "rewritten", on: Device.web_reader!)
      path = written_back.absolute_path

      written_back.release!

      expect(described_class.where(id: written_back.id)).to be_empty
      expect(path).not_to exist
    end
  end
end
