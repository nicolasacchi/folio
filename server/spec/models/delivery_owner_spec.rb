require "rails_helper"

# Whose book it is on a Kindle (Delivery#owner) and what changing that does
# to the reading the Kindle recorded.
RSpec.describe Delivery, "owner" do
  let(:book) { create(:book) }
  let(:device) { create(:device) }
  let(:nicola) { create(:user, email_address: "nicola@example.com") }
  # Older than anything that happens here: a new reader moves the queue version too.
  let(:serena) { create(:user, email_address: "serena@example.com", updated_at: 1.day.ago) }

  def kindle_sample(user: nil, at: 1.day.ago, percent: 10)
    ReadingSample.create!(book: book, device: device, user: user, sampled_at: at, progress_percent: percent, source: "kindle")
  end

  it "is nobody by default: a shared book" do
    delivery = create(:delivery, book: book, device: device)

    expect(delivery.owner).to be_nil
    expect(described_class.shared).to include(delivery)
  end

  describe "#give_to!" do
    it "sets the owner and gives them the reading nobody had" do
      delivery = create(:delivery, book: book, device: device)
      unowned = kindle_sample

      expect(delivery.give_to!(serena)).to be(true)

      expect(delivery.reload.owner).to eq(serena)
      expect(unowned.reload.user).to eq(serena)
    end

    it "leaves another reader's samples theirs when the book changes hands" do
      delivery = create(:delivery, book: book, device: device, owner: nicola)
      his = kindle_sample(user: nicola, at: 3.days.ago)
      unowned = kindle_sample(at: 2.days.ago, percent: 20)

      delivery.give_to!(serena)

      expect(his.reload.user).to eq(nicola)
      expect(unowned.reload.user).to eq(serena)
    end

    describe "the bookmark the Kindle holds for the book (its reading state)" do
      # A state with its bundle on disk, as an upload leaves it.
      def bookmark(user: nil, bytes: "bundle")
        ReadingState.new(book: book, device: device, user: user).store!(bytes, content_mtime: 1.hour.ago)
      end

      it "gives nobody's to the new owner, bundle included" do
        delivery = create(:delivery, book: book, device: device)
        nobodys = bookmark(bytes: "read so far")

        delivery.give_to!(serena)

        expect(nobodys.reload.user).to eq(serena)
        expect(File.binread(nobodys.absolute_path)).to eq("read so far")
        expect(nobodys.absolute_path).to eq(Library.reading_state_path(book, device, serena))
        expect(Library.reading_state_path(book, device)).not_to exist
      end

      it "moves the bundle only once the change of owner is committed" do
        delivery = create(:delivery, book: book, device: device)
        nobodys = bookmark(bytes: "read so far")

        described_class.transaction do
          delivery.give_to!(serena)
          raise ActiveRecord::Rollback
        end

        expect(nobodys.reload.user).to be_nil
        expect(File.binread(nobodys.absolute_path)).to eq("read so far")
        expect(Library.reading_state_path(book, device, serena)).not_to exist
      end

      it "leaves nobody's where it is when the new owner already has one of their own" do
        delivery = create(:delivery, book: book, device: device)
        nobodys = bookmark(bytes: "nobody's")
        hers = bookmark(user: serena, bytes: "hers")

        delivery.give_to!(serena)

        expect(nobodys.reload.user).to be_nil
        expect(File.binread(nobodys.absolute_path)).to eq("nobody's")
        expect(File.binread(hers.reload.absolute_path)).to eq("hers")
      end

      it "leaves a reader's own with that reader when the book goes to somebody else, or to everyone" do
        delivery = create(:delivery, book: book, device: device, owner: nicola)
        his = bookmark(user: nicola)

        delivery.give_to!(serena)
        expect(his.reload.user).to eq(nicola)

        delivery.give_to!(nil)
        expect(his.reload.user).to eq(nicola)
      end

      it "only follows the book on that Kindle" do
        delivery = create(:delivery, book: book, device: device)
        elsewhere = create(:reading_state, book: book, device: create(:device))
        other_book = create(:reading_state, book: create(:book), device: device)

        delivery.give_to!(serena)

        expect([ elsewhere, other_book ].map { |row| row.reload.user }).to eq([ nil, nil ])
      end
    end

    it "makes the book shared again without touching anybody's samples" do
      delivery = create(:delivery, book: book, device: device, owner: nicola)
      his = kindle_sample(user: nicola)

      expect(delivery.give_to!(nil)).to be(true)

      expect(delivery.reload.owner).to be_nil
      expect(his.reload.user).to eq(nicola)
    end

    it "moves a delivered book's queue version, so the Kindle hears of it at its next probe" do
      delivery = create(:delivery, book: book, device: device, delivered_at: 2.hours.ago)
      delivery.update_column(:updated_at, 1.hour.ago)

      expect { delivery.give_to!(serena) }.to change { device.queue_version }
      expect(delivery.reload.updated_at).to be_within(5.seconds).of(Time.current)
    end

    # Until it is delivered, updated_at is the clock two grace periods run
    # from; an owner change must not wind either back.
    describe "on a book still on its way" do
      let(:queued_at) { 1.hour.ago.change(usec: 0) }

      it "leaves updated_at, and with it the queue version, where they were" do
        delivery = create(:delivery, book: book, device: device)
        delivery.update_column(:updated_at, queued_at)

        expect { delivery.give_to!(serena) }.not_to change { device.queue_version }

        expect(delivery.reload).to have_attributes(owner: serena, updated_at: queued_at)
      end

      it "does not start the preparation grace again: the book stays in the manifest" do
        file = create(:book_file, book: book, format: "azw3")
        file.update_column(:updated_at, queued_at)
        delivery = create(:delivery, book: book, device: device)
        delivery.update_column(:updated_at, queued_at)
        expect(delivery.held_back_for_preparation?(file, preparing: true)).to be(false)

        delivery.give_to!(serena)

        expect(delivery.reload.held_back_for_preparation?(file, preparing: true)).to be(false)
      end

      it "does not start the conversion-start grace again: a failed conversion still reads failed" do
        create(:book_file, book: book, format: "epub")
        delivery = create(:delivery, book: book, device: device)
        delivery.update_column(:updated_at, queued_at)
        expect(KindleCatalog::BookStatus.for(book, device).state).to eq("failed")

        delivery.give_to!(serena)

        expect(KindleCatalog::BookStatus.for(book.reload, device).state).to eq("failed")
      end

      it "stays put through several changes of hands" do
        delivery = create(:delivery, book: book, device: device)
        delivery.update_column(:updated_at, queued_at)

        delivery.give_to!(serena)
        delivery.give_to!(nil)
        delivery.give_to!(nicola)

        expect(delivery.reload).to have_attributes(owner: nicola, updated_at: queued_at)
      end
    end

    it "says false and changes nothing when the owner is already that reader" do
      delivery = create(:delivery, book: book, device: device, owner: nicola)
      unowned = kindle_sample

      expect(delivery.give_to!(nicola)).to be(false)
      expect(unowned.reload.user).to be_nil
    end
  end

  it "becomes shared when its owner is removed, and the Kindle reading becomes nobody's" do
    delivery = create(:delivery, book: book, device: device, owner: serena)
    hers = kindle_sample(user: serena)
    web = ReadingSample.create!(book: book, device: Device.web_reader!, user: serena, sampled_at: 1.day.ago,
                                progress_percent: 5, source: "web")

    serena.destroy!

    expect(delivery.reload.owner).to be_nil
    expect(hers.reload.user_id).to be_nil
    expect(ReadingSample.where(id: web.id)).not_to exist
  end
end
