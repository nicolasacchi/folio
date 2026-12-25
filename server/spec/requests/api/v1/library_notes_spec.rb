require "rails_helper"

RSpec.describe "Reading the notes in the books a program sent", type: :request do
  let!(:serena) { create(:user, email_address: "serena@example.com", name: "Serena Bianchi") }
  let!(:elmer) { create(:user, email_address: "elmer@example.com", name: "Elmer") }
  let(:token) { create(:import_token, user: serena) }
  let(:key) { "0f8fad5b-d9cb-469f-a165-70867728950e" }
  let!(:book) { create(:book, title: "The Lighthouse Diary", import_key: key) }
  let(:book_facts) { { "key" => key, "title" => "The Lighthouse Diary", "url" => book_url(book) } }

  def bearer(raw = token.raw_token) = { "Authorization" => "Bearer #{raw}" }

  def library(headers = bearer)
    get "/api/v1/library", headers: headers
    response.parsed_body["books"]
  end

  def notes(path = key, headers = bearer)
    get "/api/v1/library/#{path}/notes", headers: headers
    response.parsed_body["notes"]
  end

  def passage(content, user: serena, **facts)
    create(:annotation, book: book, user: user, content: content, added_at: Time.utc(2026, 12, 25, 10, 11, 12), **facts)
  end

  it "lists the books and gives the reader's notes in one, in the agreed shape" do
    create(:book)
    row = passage("The lamp was out.", source: "web", device: Device.web_reader!, kind: "note", note: "Who?", color: "yellow")
    passage("Not hers.", user: elmer)

    expect(library).to match([ book_facts.merge("notes" => { "count" => 1, "rev" => /\A\h{16}\z/ }) ])
    notes
    expect(response).to have_http_status(:ok)
    expect(response.parsed_body).to eq(
      "book" => book_facts,
      "notes" => [ { "id" => row.id.to_s, "kind" => "note", "text" => "The lamp was out.", "before" => "", "after" => "",
                     "note" => "Who?", "made_at" => "2026-12-25T10:11:12Z", "share" => nil, "where" => "web" } ],
      "withheld" => []
    )
  end

  it "names what it does not give, so that nobody takes it for deleted" do
    create(:delivery, book: book, owner: serena)
    rows = [ passage("Nobody's.", user: nil), passage(nil) ]
    notes
    expect(response.parsed_body["withheld"]).to eq([ rows.last.id.to_s ])

    create(:delivery, book: book, owner: elmer)
    expect(notes).to eq([])
    expect(response.parsed_body["withheld"]).to eq(rows.map { |row| row.id.to_s })

    rows.first.update!(user: elmer)
    rows.last.destroy!
    notes
    expect(response.parsed_body["withheld"]).to eq([])
  end

  it "gives each token its own reader's notes in the same book" do
    passage("Hers.")
    passage("His.", user: elmer)

    expect(notes.pluck("text")).to eq([ "Hers." ])
    expect(notes(key, bearer(create(:import_token, user: elmer).raw_token)).pluck("text")).to eq([ "His." ])
  end

  it "no longer has a highlight that was deleted, and says that something changed" do
    row = passage("The lamp was out.")
    passage("The lamp was lit.")
    before = library.sole["notes"]

    row.destroy!

    expect(library.sole["notes"]).to include("count" => 1).and(satisfy { |now| now["rev"] != before["rev"] })
    expect(notes.pluck("text")).to eq([ "The lamp was lit." ])
  end

  it "finds the notes of a book that was merged into another" do
    create(:book_file, :on_disk, book: book, format: "epub")
    passage("The lamp was out.")
    other = create(:book, title: "The Lighthouse Diary")

    Library::MergeBooks.call(book, other)

    expect(library.sole).to include("url" => book_url(other), "notes" => include("count" => 1))
    expect(notes.pluck("text")).to eq([ "The lamp was out." ])
  end

  it "knows no key but those of books that were sent and are still there" do
    [ SecureRandom.uuid, "diary", book.public_id ].each do |unknown|
      notes(unknown)
      expect(response).to have_http_status(:not_found)
      expect(response.parsed_body).to match("error" => be_present)
    end

    book.destroy!
    notes
    expect(response).to have_http_status(:not_found)
    expect(library).to eq([])
  end

  it "refuses no token, a wrong one, a revoked one and that of a Kindle" do
    device = create(:device)
    revoked = create(:import_token, user: serena).tap(&:destroy!)

    [ {}, bearer("0" * 40), bearer(revoked.raw_token), bearer(device.raw_token), { "X-Api-Token" => device.raw_token } ].each do |headers|
      [ -> { library(headers) }, -> { notes(key, headers) } ].each do |call|
        call.call
        expect(response).to have_http_status(:unauthorized)
        expect(response.parsed_body).to match("error" => be_present)
      end
    end
  end
end
