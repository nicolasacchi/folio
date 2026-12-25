require "rails_helper"

RSpec.describe "Sending a book from another program", type: :request do
  let!(:serena) { create(:user, email_address: "serena@example.com", name: "Serena Bianchi") }
  let!(:token) { create(:import_token, user: serena) }
  let(:key) { "0f8fad5b-d9cb-469f-a165-70867728950e" }
  let(:epub) { SentEpub.build(title: "The Lighthouse Diary", author: "Serena Bianchi") }

  before { SentEpub.stub_calibre(self) }

  def headers(raw = token.raw_token)
    { "Authorization" => "Bearer #{raw}", "CONTENT_TYPE" => "application/epub+zip" }
  end

  def put_book(body = epub, path: key, headers: self.headers)
    put "/api/v1/library/#{path}", params: body, headers: headers
  end

  def expect_error(status, message = be_present)
    expect(response).to have_http_status(status)
    expect(response.parsed_body).to match("error" => message)
    expect(Book.count).to eq(0)
  end

  def left_behind = Dir.glob(UploadsController::STASH_ROOT.join("*")).sort

  it "answers 201 with the new book, then 200 for the same file and for a new version" do
    put_book(path: "#{key}?category=fiction/sf")

    book = Book.sole
    expect(response).to have_http_status(:created)
    expect(response.parsed_body).to eq(
      "status" => "created",
      "book" => { "public_id" => book.public_id, "title" => "The Lighthouse Diary", "url" => book_url(book) },
      "kindle" => nil
    )
    expect(book.category).to eq("fiction/sf")

    put_book
    expect(response).to have_http_status(:ok)
    expect(response.parsed_body).to include("status" => "unchanged")

    put_book(SentEpub.build(title: "The Lighthouse Diaries", author: "Serena Bianchi"))
    expect(response).to have_http_status(:ok)
    expect(response.parsed_body).to include(
      "status" => "updated", "book" => include("public_id" => book.public_id, "title" => "The Lighthouse Diaries")
    )
  end

  it "says what became of the way to the Kindle when that was asked for" do
    put_book(path: "#{key}?kindle=1")
    expect(response.parsed_body["kindle"]).to eq("status" => "none", "device" => nil)

    create(:device, name: "kindle-serena")
    put_book(path: "#{key}?kindle=1")
    expect(response.parsed_body["kindle"]).to eq("status" => "queued", "device" => "kindle-serena")
    put_book(path: "#{key}?kindle=1")
    expect(response.parsed_body["kindle"]).to eq("status" => "already", "device" => "kindle-serena")
  end

  it "leaves no upload behind, whatever becomes of it" do
    expect {
      put_book
      put_book("not a book")
      allow(Library::Import).to receive(:call).and_raise(Library::Import::NotReplaceable, "No.")
      put_book
    }.not_to(change { left_behind })
  end

  describe "who may" do
    it "refuses a call without a token or with an unknown one" do
      put_book(headers: { "CONTENT_TYPE" => "application/epub+zip" })
      expect_error(:unauthorized)

      put_book(headers: headers("0" * 40))
      expect_error(:unauthorized)
    end

    it "refuses a revoked token" do
      token.destroy!

      put_book

      expect_error(:unauthorized)
    end

    it "refuses the token of a Kindle, and the device API refuses the token of a program" do
      put_book(headers: headers(create(:device).raw_token))
      expect_error(:unauthorized)

      get "/api/v1/manifest", headers: { "X-Api-Token" => token.raw_token }
      expect(response).to have_http_status(:unauthorized)
      get "/api/v1/manifest", headers: { "Authorization" => "Bearer #{token.raw_token}" }
      expect(response).to have_http_status(:unauthorized)
    end

    it "notes when the token was used" do
      expect { put_book }.to change { token.reload.last_used_at }.from(nil)
    end
  end

  describe "what is refused" do
    it "wants a lower-case uuid as the key" do
      [ key.upcase, "diary", "#{key}0", "#{key}.epub" ].each do |bad|
        put_book(path: bad)
        expect_error(:unprocessable_content, /uuid/)
      end
    end

    it "wants a category of the taxonomy" do
      %w[fiction/unheard_of Fiction/SF fiction/ ../etc].each do |bad|
        put_book(path: "#{key}?category=#{bad}")
        expect_error(:unprocessable_content, /category/)
      end
    end

    it "refuses a body over the limit" do
      stub_const("Api::V1::LibraryController::MAX_BYTES", epub.bytesize - 1)

      expect { put_book }.not_to(change { left_behind })

      expect_error(:content_too_large)
    end

    it "refuses a body over the limit that does not say how long it is" do
      stub_const("Api::V1::LibraryController::MAX_BYTES", epub.bytesize - 1)
      env = Rack::MockRequest.env_for("http://www.example.com/api/v1/library/#{key}", method: "PUT", input: epub,
                                      "CONTENT_TYPE" => "application/epub+zip",
                                      "HTTP_AUTHORIZATION" => "Bearer #{token.raw_token}")
      env.delete("CONTENT_LENGTH")

      answer = Rack::MockResponse.new(*Rails.application.call(env))

      expect(answer.status).to eq(413)
      expect(JSON.parse(answer.body)).to match("error" => be_present)
      expect(Book.count).to eq(0)
    end

    it "takes a body of exactly the limit" do
      stub_const("Api::V1::LibraryController::MAX_BYTES", epub.bytesize)

      put_book

      expect(response).to have_http_status(:created)
    end

    it "refuses a zip that is no EPUB, and what is no zip at all" do
      [ DrmFixture.zip([ [ "chapter.txt", "Hello" ] ]), "%PDF-1.4" ].each do |body|
        put_book(body)
        expect_error(:unsupported_media_type, /EPUB/)
      end
    end

    it "says why the file of a book cannot be replaced" do
      put_book
      FileUtils.rm_f(Book.sole.file_for("epub").absolute_path)

      put_book(SentEpub.build(title: "The Lighthouse Diaries"))

      expect(response).to have_http_status(:conflict)
      expect(response.parsed_body).to match("error" => /“The Lighthouse Diary” cannot be replaced: its EPUB is gone/)
    end

    it "asks to come back later while the database is busy" do
      allow(Library::Import).to receive(:call).and_raise(ActiveRecord::StatementTimeout)

      put_book

      expect_error(:service_unavailable, "database busy")
      expect(response.headers["Retry-After"]).to eq("60")
    end
  end
end
