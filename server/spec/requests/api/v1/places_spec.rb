require "rails_helper"

RSpec.describe "POST /api/v1/books/:public_id/places", type: :request do
  let(:book) { create(:book) }
  let(:kindle) { create(:device) }
  let!(:delivery) { create(:delivery, book: book, device: kindle, delivered_at: 1.day.ago) }
  let(:after) { novel.sub("<p class=\"calibre1\">Paragraph 50 ", "<p class=\"calibre1\">Serena put a paragraph here.</p>\\0") }
  let(:file) { kindle_text_file(book) }
  let!(:from) { file.sha256 }
  let!(:to) do
    Reader::KindleText.keep(file, path: file.absolute_path, sha256: from)
    MobiFixture.write_with_halves(file.absolute_path, kf8: after)
    file.update!(sha256: Library.sha256(file.absolute_path))
    file.sha256
  end

  def ask(token: kindle.raw_token, **question)
    post "/api/v1/books/#{book.public_id}/places", params: { from: from, to: to, **question }, as: :json,
      headers: { "X-Api-Token" => token }
    response.parsed_body
  end

  it "answers every offset and every range, in the order they were asked" do
    numbers = [ 150, 2, 90, 50 ]
    whole = ->(text, number) { [ offset_of(text, number), offset_of(text, number) + page_at(number)["exact"].bytesize ] }
    cut = novel.sub(%r{<p[^>]*>Paragraph 90 .*?</p>}, "")
    MobiFixture.write_with_halves(file.absolute_path, kf8: cut)
    file.update!(sha256: Library.sha256(file.absolute_path))

    answer = ask(to: file.sha256, offsets: numbers.map { |number| offset_of(novel, number) },
      ranges: numbers.map { |number| whole.call(novel, number) })

    expect(response).to have_http_status(:ok)
    expect(answer["offsets"].map { |place| place["how"] }).to eq(%w[same same near same])
    expect(answer["offsets"].map { |place| place["at"] })
      .to eq([ offset_of(cut, 150), offset_of(cut, 2), offset_of(cut, 91), offset_of(cut, 50) ])
    expect(answer["ranges"]).to eq([ whole.call(cut, 150), whole.call(cut, 2), nil, whole.call(cut, 50) ])
  end

  it "answers a Kindle that holds a book it is asked to remove" do
    delivery.request_eviction!("space")

    expect(ask(offsets: [ offset_of(novel, 60) ])["offsets"]).to eq([ { "at" => offset_of(after, 60), "how" => "same" } ])
    expect(response.parsed_body["ranges"]).to eq([])
  end

  it "says so when it does not know one of the versions" do
    [ { from: "a" * 64 }, { to: "a" * 64 }, { from: nil }, { to: "" } ].each do |names|
      expect(ask(offsets: [ 1 ], **names)).to eq("error" => "unknown version")
      expect(response).to have_http_status(:not_found)
    end
  end

  it "does not know a text it cannot read or that has no words, on either side: no highlight is gone because of it" do
    question = { offsets: [ offset_of(novel, 60) ], ranges: [ [ offset_of(novel, 60), offset_of(novel, 60) + 40 ] ] }
    [ -> { MobiFixture.make_unreadable(file.absolute_path) },
      -> { MobiFixture.write_with_halves(file.absolute_path, kf8: "<html><body><img src=\"1.jpg\"/></body></html>") } ].each do |change|
      change.call
      file.update!(sha256: Library.sha256(file.absolute_path))

      [ { from: from, to: file.sha256 }, { from: file.sha256, to: from } ].each do |versions|
        expect(ask(**versions, **question)).to eq("error" => "unknown version")
        expect(response).to have_http_status(:not_found)
      end
    end
  end

  it "refuses what is no list of offsets, and more than two thousand" do
    [ { offsets: "12" }, { offsets: [ "12" ] }, { offsets: [ -1 ] }, { offsets: [ 1 ] * 2001 },
      { ranges: [ 1, 2 ] }, { ranges: [ [ 1 ] ] }, { ranges: [ [ 1, nil ] ] } ].each do |question|
      ask(**question)
      expect(response).to have_http_status(:unprocessable_content), question.inspect.first(60)
    end
  end

  it "tells another Kindle nothing" do
    ask(token: create(:device).raw_token, offsets: [ 1 ])
    expect(response).to have_http_status(:not_found)
    ask(token: "wrong", offsets: [ 1 ])
    expect(response).to have_http_status(:unauthorized)
  end
end
