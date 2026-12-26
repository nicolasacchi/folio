require "rails_helper"

# A book whose days on a Kindle are over (Deliveries::Expiry), from the moment
# Folio asks for its removal until the Kindle has carried it out. Somebody can
# still open it, or make a note in it, at any time in between.
RSpec.describe "A book that is about to leave a Kindle by itself", type: :request do
  include SidecarCapture

  let!(:serena) { create(:user, email_address: "serena@example.com", name: "Serena") }
  let!(:device) { create(:device) }
  let!(:book) { create(:book) }
  let!(:delivery) { create(:delivery, book: book, device: device, owner: serena, delivered_at: 15.days.ago, keep_days: 14) }

  before do
    create(:book_file, book: book, format: "azw3")
    delivery.request_eviction!("expired")
  end

  def upload(body, at: Time.current, from: device)
    put "/api/v1/books/#{book.public_id}/reading_state", params: body,
      headers: { "X-Api-Token" => from.raw_token, "CONTENT_TYPE" => "application/gzip", "X-Sdr-Mtime" => at.to_i.to_s }
  end

  def manifest
    get "/api/v1/manifest", headers: { "X-Api-Token" => device.raw_token }
    response.parsed_body.slice("items", "removals").transform_values { |list| list.map { |entry| entry["id"] } }
  end

  def stays_for_good = have_attributes(evict_requested_at: nil, keep_days: nil)
  def stays_for_now = have_attributes(evict_requested_at: nil, keep_days: 14)

  describe "the upload a Kindle makes right before it deletes the book" do
    it "is stored and refused when it brings a note: the book stays for good, and the next upload is taken" do
      last_words = bundle(capture("camus_reader1"))
      upload(last_words)

      expect(response).to have_http_status(:conflict)
      expect(File.binread(book.reading_states.sole.absolute_path)).to eq(last_words)
      expect(book.annotations.where(user: serena, kind: "highlight")).to be_present
      expect(delivery.reload).to stays_for_good

      upload(last_words)
      expect(response).to have_http_status(:ok)
      expect(manifest).to eq("items" => [ book.public_id ], "removals" => [])
    end

    it "is stored and refused when somebody has just read in it: the book stays for now" do
      upload("where she is")

      expect(response).to have_http_status(:conflict)
      expect(File.binread(book.reading_states.sole.absolute_path)).to eq("where she is")
      expect(delivery.reload).to stays_for_now

      upload("where she is later")
      expect(response).to have_http_status(:ok)
      expect(File.binread(book.reading_states.sole.absolute_path)).to eq("where she is later")
    end

    it "lets the book go when it says nothing new" do
      upload("an old place", at: 20.days.ago)

      expect(response).to have_http_status(:ok)
      expect(delivery.reload).to be_evict_requested
    end

    it "lets a book go that somebody asked to remove, whatever is in it" do
      delivery.update!(evict_reason: "requested from web")

      upload(bundle(capture("camus_reader1")))

      expect(response).to have_http_status(:ok)
      expect(delivery.reload).to be_evict_requested
    end

    it "is taken from another Kindle, and keeps the book on this one" do
      other = create(:device)
      create(:delivery, :delivered, book: book, device: other, owner: serena)

      upload("where she is", from: other)

      expect(response).to have_http_status(:ok)
      expect(delivery.reload).to stays_for_now
    end
  end

  describe "the manifest" do
    it "asks for the removal while nobody wants the book" do
      expect(manifest).to eq("items" => [], "removals" => [ book.public_id ])
    end

    it "lists the book again when there is a note in it by now, or a reader" do
      state = create(:reading_state, book: book, device: device, user: serena, content_mtime: 1.day.ago)
      expect(manifest).to eq("items" => [ book.public_id ], "removals" => [])
      expect(delivery.reload).to stays_for_now

      state.destroy!
      delivery.request_eviction!("expired")
      create(:annotation, book: book, device: device)
      expect(manifest).to eq("items" => [ book.public_id ], "removals" => [])
      expect(delivery.reload).to stays_for_good
    end
  end

  describe "the website" do
    before { post session_path, params: { email_address: serena.email_address, password: "password" } }

    it "keeps the book for good at once when somebody marks a passage" do
      post "/books/#{book.id}/read/annotations",
        params: { kind: "highlight", cfi: "epubcfi(/6/2!/4)", content: "A passage.", color: "yellow" }

      expect(response).to have_http_status(:created)
      expect(delivery.reload).to stays_for_good
    end

    it "keeps it for now at once when somebody reads in it" do
      put read_book_position_path(book), params: { cfi: "epubcfi(/6/2!/4)", fraction: 0.4, percent: 40 }

      expect(response).to have_http_status(:ok)
      expect(delivery.reload).to stays_for_now
    end
  end

  describe "the next report" do
    def report(**body)
      post "/api/v1/device/status", params: body.to_json,
        headers: { "X-Api-Token" => device.raw_token, "CONTENT_TYPE" => "application/json" }
    end

    it "takes the removal back when somebody reads in the book, also after a pass with errors" do
      create(:reading_state, book: book, device: device, user: serena, content_mtime: 1.hour.ago)

      report(sync: { errors: 1, skipped: [ { id: book.public_id, reason: "book_in_use" } ] })

      expect(delivery.reload).to stays_for_now
    end

    it "takes it back when the Kindle no longer sends what is read on it" do
      report(features: { removals: true, sdr_push: false })

      expect(delivery.reload).to stays_for_now
    end
  end
end
