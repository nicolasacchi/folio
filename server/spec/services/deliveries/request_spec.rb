require "rails_helper"

# The one body behind the web button and the Kindle's catalog. The web
# controller's wording and behaviour are pinned by spec/requests/deliveries_spec.rb.
RSpec.describe Deliveries::Request do
  include ActiveSupport::Testing::TimeHelpers

  let(:device) { create(:device) }
  let(:book) { create(:book) }

  def call(**options) = described_class.call(book: book, device: device, **options)

  describe "a new send" do
    it "creates the delivery and records where it came from" do
      create(:book_file, book: book, format: "azw3")

      result = call(via: "kindle")

      expect(result).to have_attributes(outcome: :queued, variant_switched: false)
      expect(result).to be_queued
      expect(result).to be_fresh
      expect(result.delivery).to have_attributes(device: device, book: book, requested_via: "kindle", variant: "auto")
    end

    it "defaults to the web" do
      create(:book_file, book: book, format: "azw3")

      expect(call.delivery.requested_via).to eq("web")
    end

    it "builds the Kindle copy of a book that has one, converts a book that does not" do
      create(:book_file, book: book, format: "azw3")
      expect { call }.to have_enqueued_job(PrepareKindleFileJob).with(book.id)

      other = create(:book)
      create(:book_file, book: other, format: "epub")
      expect { described_class.call(book: other, device: device) }
        .to have_enqueued_job(EnsureKindleFormatJob).with(other.id, force: true)
    end

    it "applies the requested variant to a new row, which is not a switch" do
      result = call(variant: "original")

      expect(result.delivery.variant).to eq("original")
      expect(result.variant_switched).to be(false)
    end
  end

  describe "an existing one" do
    let!(:row) { create(:delivery, book: book, device: device, requested_via: "web") }

    it "is already, and leaves the origin and the variant alone when none is asked for" do
      row.update!(variant: "text")

      result = call(via: "kindle")

      expect(result).to have_attributes(outcome: :already, variant_switched: false)
      expect(result).not_to be_queued
      expect(result.delivery).to have_attributes(requested_via: "web", variant: "text")
    end

    it "switches the variant of an already-queued copy" do
      result = call(variant: "text")

      expect(result).to have_attributes(outcome: :already, variant_switched: true)
      expect(row.reload.variant).to eq("text")
    end

    it "re-arms a removed row, takes the new origin, and clears what the removal set" do
      row.update!(delivered_at: 2.days.ago, removed_at: 1.day.ago, evict_requested_at: 1.day.ago, evict_reason: "x")

      result = call(via: "kindle")

      expect(result).to have_attributes(outcome: :rearmed, variant_switched: false)
      expect(result).to be_queued
      expect(row.reload).to have_attributes(removed_at: nil, delivered_at: nil, evict_requested_at: nil,
                                            evict_reason: nil, requested_via: "kindle")
    end

    it "re-arms a row whose removal is only requested (the web's behaviour)" do
      row.update!(delivered_at: 2.days.ago, evict_requested_at: 1.hour.ago, evict_reason: "x")

      result = call

      expect(result.outcome).to eq(:rearmed)
      expect(row.reload).to have_attributes(delivered_at: nil, evict_requested_at: nil)
    end

    it "takes the days of the latest send without starting the clocks of a book on its way again" do
      row.update_columns(keep_days: 14, updated_at: 2.hours.ago)

      expect { call }.not_to(change { row.reload.updated_at })

      expect(row.keep_days).to be_nil
    end

    describe "with days" do
      def leaves?
        Deliveries::Expiry.call(device)
        row.reload.evict_requested?
      end

      it "starts them again, for a book sent for good before, for days, and for one somebody kept" do
        [ nil, 14 ].each do |before|
          row.update!(delivered_at: 20.days.ago, keep_days: before)
          expect(call(keep_days: 14).outcome).to eq(:already)
          expect(leaves?).to be(false), before.inspect
        end

        row.update!(delivered_at: 20.days.ago)
        row.request_eviction!("expired")
        row.cancel_eviction!
        call(keep_days: 14)
        expect(leaves?).to be(false)

        travel_to(15.days.from_now) { expect(leaves?).to be(true) }
      end

      it "does not take a book for arrived that is still on its way" do
        call(keep_days: 14)

        expect(row.reload.delivered_at).to be_nil
      end
    end

    it "does not call a variant chosen while re-arming a switch" do
      row.update!(removed_at: 1.day.ago, delivered_at: 2.days.ago)

      expect(call(variant: "original").variant_switched).to be(false)
    end
  end

  # Two connections, as in two requests: this one is not in a transaction of the
  # example's.
  describe "a send while a report of the Kindle is taken in" do
    self.use_transactional_tests = false

    after { [ Delivery, Book, Device ].each(&:delete_all) }

    it "is not lost to a removal asked for in between" do
      row = create(:delivery, book: book, device: device, delivered_at: 20.days.ago, keep_days: 14)
      report = nil
      allow_any_instance_of(Delivery).to receive(:keep_for!).and_wrap_original do |original, *days|
        report = Thread.new do
          ActiveRecord::Base.connection_pool.with_connection do
            Delivery.transaction { Deliveries::Expiry.call(Device.find(device.id)) }
          end
        end
        report.join(1)
        original.call(*days)
      end

      call
      report.join

      expect(row.reload).to have_attributes(evict_requested_at: nil, keep_days: nil)
    end
  end

  describe "whose book it is" do
    let(:nicola) { create(:user, email_address: "nicola@example.com") }
    let(:serena) { create(:user, email_address: "serena@example.com") }

    it "gives a new delivery to the reader who sends it, and to nobody without one" do
      expect(call(reader: serena).delivery.owner).to eq(serena)
      expect(described_class.call(book: create(:book), device: device).delivery.owner).to be_nil
    end

    it "leaves an already active delivery with its owner" do
      row = create(:delivery, book: book, device: device, owner: nicola)

      expect(call(reader: serena).outcome).to eq(:already)
      expect(call(reader: serena, variant: "text").variant_switched).to be(true)
      expect(call(reader: nil).outcome).to eq(:already)

      expect(row.reload.owner).to eq(nicola)
    end

    it "gives a removed delivery to whoever sends it again" do
      row = create(:delivery, book: book, device: device, owner: nicola, delivered_at: 2.days.ago, removed_at: 1.day.ago)

      expect(call(reader: serena).outcome).to eq(:rearmed)

      expect(row.reload.owner).to eq(serena)
    end

    it "makes a removed delivery nobody's when it is sent again by no reader" do
      row = create(:delivery, book: book, device: device, owner: nicola, delivered_at: 2.days.ago, removed_at: 1.day.ago)

      call(via: "kindle")

      expect(row.reload.owner).to be_nil
    end

    it "keeps the owner of a book whose removal is only taken back: it never left the Kindle" do
      row = create(:delivery, book: book, device: device, owner: nicola, delivered_at: 2.days.ago,
                              evict_requested_at: 1.hour.ago)

      expect(call(reader: serena).outcome).to eq(:rearmed)

      expect(row.reload.owner).to eq(nicola)
    end

    describe "the reading that Kindle holds of the book for nobody" do
      let!(:sample) do
        ReadingSample.create!(book: book, device: device, sampled_at: 3.days.ago, progress_percent: 4, source: "kindle")
      end
      let!(:bookmark) { create(:reading_state, book: book, device: device, content_mtime: 3.days.ago) }

      def whose = [ sample.reload.user, bookmark.reload.user ]

      it "goes to whoever sends a removed book again, samples and bookmark, as when the book is given" do
        row = create(:delivery, book: book, device: device, delivered_at: 2.days.ago, removed_at: 1.day.ago)

        call(reader: serena)

        expect(row.reload.owner).to eq(serena)
        expect(whose).to eq([ serena, serena ])
      end

      it "goes to the sender of a new delivery too" do
        call(reader: serena)

        expect(whose).to eq([ serena, serena ])
      end

      it "stays nobody's when the book is sent again by no reader" do
        create(:delivery, book: book, device: device, delivered_at: 2.days.ago, removed_at: 1.day.ago)

        call(via: "kindle")

        expect(whose).to eq([ nil, nil ])
      end

      it "stays nobody's when a removal is only taken back, and when the book is already there" do
        row = create(:delivery, book: book, device: device, delivered_at: 2.days.ago, evict_requested_at: 1.hour.ago)

        expect(call(reader: serena).outcome).to eq(:rearmed)
        expect(call(reader: serena).outcome).to eq(:already)

        expect(row.reload.owner).to be_nil
        expect(whose).to eq([ nil, nil ])
      end

      it "leaves the sender's own bookmark and another reader's as they are" do
        create(:delivery, book: book, device: device, owner: nicola, delivered_at: 2.days.ago, removed_at: 1.day.ago)
        his = create(:reading_state, book: book, device: device, user: nicola)
        hers = create(:reading_state, book: book, device: device, user: serena)

        call(reader: serena)

        expect([ his.reload.user, hers.reload.user, bookmark.reload.user ]).to eq([ nicola, serena, nil ])
      end
    end
  end

  describe "refusals" do
    it "refuses an external entry, writing nothing" do
      entry = create(:book, external_entry: true, store: "Kobo")

      expect { described_class.call(book: entry, device: device) }.not_to change { Delivery.count }
      expect(described_class.call(book: entry, device: device)).to have_attributes(outcome: :external)
      expect(described_class.call(book: entry, device: device)).to be_refused
    end

    it "refuses a book that DRM keeps from every Kindle, enqueuing nothing" do
      create(:book_file, book: book, format: "epub", drm: "adept")

      result = nil
      expect { result = call }.not_to have_enqueued_job(PrepareKindleFileJob)
      expect { call }.not_to have_enqueued_job(EnsureKindleFormatJob)
      expect(result).to have_attributes(outcome: :drm_blocked, delivery: nil)
      expect(Delivery.count).to eq(0)
    end
  end
end
