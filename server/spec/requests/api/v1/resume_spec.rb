require "rails_helper"

# Where a reader left a book on the website, as the Kindle hears of it: the
# manifest's items[].resume and GET books/:public_id/resume (see
# Reader::WebPlace).
RSpec.describe "API v1 resume (the website's place)", type: :request do
  let!(:device) { create(:device, daemon_features: { "resume" => true }) }
  let(:headers) { { "X-Api-Token" => device.raw_token } }
  let!(:serena) { create(:user, email_address: "serena@example.com", name: "Serena") }
  let!(:elmer) { create(:user, email_address: "elmer@example.com", name: "Elmer") }
  let(:book) { create(:book) }
  let!(:file) { kindle_text_file(book) }
  let!(:delivery) { create(:delivery, book: book, device: device, owner: serena, delivered_at: 1.day.ago) }

  before do
    allow_any_instance_of(BookFile).to receive(:needs_preparation?).and_return(false)
    allow(Library::HomeCovers).to receive(:ensure).and_return(nil)
  end

  def left_at(number, reader, percent: 60.0, **attributes)
    create(:reader_position, book: book, user: reader, fraction: percent / 100, percent: percent,
           context: page_at(number), **attributes)
  end

  def located(...) = Reader::WebPlace.locate!(left_at(...))

  def item
    get "/api/v1/manifest", headers: headers
    response.parsed_body["items"].sole
  end

  def ask(reader)
    named = reader.is_a?(User) ? reader.id.to_s : reader
    get "/api/v1/books/#{book.public_id}/resume", headers: headers.merge({ "X-Reader-Id" => named }.compact)
    response.parsed_body
  end

  def offer_of(place, number)
    { "position" => offset_of(novel, number), "length" => novel.bytesize, "percent" => place.percent,
      "at" => place.updated_at.to_i, "exact" => true, "sha256" => file.sha256 }
  end

  describe "the manifest" do
    it "gives each reader's own place in the file the item is about" do
      hers = located(120, serena)
      his = located(40, elmer, percent: 20.0)

      expect(item["resume"]).to eq(serena.id.to_s => offer_of(hers, 120), elmer.id.to_s => offer_of(his, 40))
      expect(item["resume"].values.map { |offer| offer["sha256"] }).to all(eq(item["sha256"]))
    end

    it "asks for a place that is not worked out yet, and leaves it out until it is" do
      place = left_at(120, serena)

      expect { expect(item["resume"]).to eq({}) }.to have_enqueued_job(LocateWebPositionJob).with(book.id, serena.id)
      LocateWebPositionJob.perform_now(book.id, serena.id)

      expect(item["resume"]).to eq(serena.id.to_s => offer_of(place, 120))
    end

    it "drops a place that counts in the file the Kindle had before" do
      located(120, serena)
      MobiFixture.write_with_halves(file.absolute_path, kf8: novel(300))
      file.update!(sha256: Library.sha256(file.absolute_path))

      expect(item["resume"]).to eq({})
    end

    it "does not ask again and again for a book that has no place, such as a PDF" do
      file.destroy!
      create(:book_file, :on_disk, book: book, format: "pdf")
      book.reload # still holds the file it had
      located(120, serena)

      expect { expect(item["resume"]).to eq({}) }.not_to have_enqueued_job(LocateWebPositionJob)
    end

    it "a Kindle that does not know resume gets the manifest it always got" do
      left_at(120, serena)

      [ nil, { "positions" => true }, { "resume" => false } ].each do |features|
        device.update!(daemon_features: features)
        expect { expect(item).not_to have_key("resume") }.not_to have_enqueued_job(LocateWebPositionJob)
      end
    end

    it "names nobody's place while reader profiles are off" do
      located(120, serena)
      device.update!(reader_profiles: false)

      expect(item).not_to have_key("resume")
    end
  end

  describe "GET books/:public_id/resume" do
    it "answers with the page saved a moment ago, not the one worked out before" do
      place = located(120, serena, updated_at: 5.minutes.ago)
      place.update!(context: page_at(130), percent: 65.0, fraction: 0.65)

      expect(ask(serena)).to eq("ok" => true, "v" => 1, "resume" => offer_of(place, 130))
      expect(response).to have_http_status(:ok)
    end

    it "never offers Serena's place to Elmer" do
      located(120, serena)

      expect(ask(elmer)).to eq("ok" => true, "v" => 1, "resume" => nil)
    end

    it "is the owner's place when no reader is named, and nobody's for a shared book" do
      place = located(120, serena)
      expect(ask(nil)["resume"]).to eq(offer_of(place, 120))

      delivery.update!(owner: nil)
      expect(ask(nil)["resume"]).to be_nil
    end

    it "refuses a reader Folio does not know instead of answering for the owner" do
      located(120, serena)

      [ "999999", "serena", "" ].each do |id|
        expect(ask(id)).to eq("error" => "unknown reader")
        expect(response).to have_http_status(:unprocessable_content)
      end
    end

    it "is not found for a book this Kindle was not given" do
      delivery.update!(removed_at: Time.current)

      ask(serena)

      expect(response).to have_http_status(:not_found)
    end
  end
end
