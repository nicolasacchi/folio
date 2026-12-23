require "rails_helper"

RSpec.describe "Annotations index", type: :request do
  let!(:user) { create(:user) }

  before do
    post session_path, params: { email_address: user.email_address, password: "password" }
  end

  it "explains the Kindle-location abbreviation on a location label" do
    book = create(:book)
    device = create(:device)
    create(:annotation, book: book, device: device, location_start: 340, location_end: 355)

    get annotations_path

    expect(response.body).to include(%(<abbr title="Kindle location, not a page number">loc.</abbr>))
  end

  it "does not render the abbreviation when there is no location" do
    book = create(:book)
    device = create(:device)
    create(:annotation, book: book, device: device, location_start: nil, page: nil)

    get annotations_path

    expect(response.body).not_to include("<abbr")
  end

  describe "who made each highlight and note" do
    let(:kindle) { create(:device, name: "kindle-pw12") }
    let(:book) { create(:book) }

    before do
      create(:annotation, book: book, device: kindle, user: user, content: "His passage.")
      create(:annotation, book: book, device: kindle, content: "A passage of nobody's.")
    end

    # { passage => the line under it }
    def footers
      Nokogiri::HTML(response.body).css("blockquote.annotation").to_h do |quote|
        [ quote.at_css(".annotation-content").text, quote.at_css("footer").text.squish ]
      end
    end

    def chips = Nokogiri::HTML(response.body).css(".chips a").to_h { |link| [ link.text, link ] }

    context "with two readers" do
      let!(:serena) { create(:user, email_address: "serena@example.com", name: "Serena") }

      before { create(:annotation, book: book, device: kindle, user: serena, kind: "note", content: "Her note.") }

      it "names the reader after the Kindle, and nobody for nobody's" do
        get annotations_path

        expect(footers["His passage."]).to end_with("kindle-pw12 · User")
        expect(footers["Her note."]).to end_with("kindle-pw12 · Serena")
        expect(footers["A passage of nobody's."]).to end_with("kindle-pw12")
      end

      it "lists one reader's highlights and notes with ?reader=, and marks their chip" do
        get annotations_path(reader: serena.id)

        expect(footers.keys).to eq([ "Her note." ])
        expect(chips.select { |_text, link| link["class"].include?("stamp--ready") }.keys).to contain_exactly("all 1", "Serena")
      end

      it "keeps the kind and the search when the reader changes, and the reader when they change" do
        create(:annotation, book: book, device: kindle, user: serena, content: "Her passage.")

        get annotations_path(reader: serena.id, kind: "highlight", q: "passage")

        expect(footers.keys).to eq([ "Her passage." ])
        query = ->(text) { Rack::Utils.parse_query(URI(chips.fetch(text)["href"]).query) }
        expect(query.call("User")).to eq("kind" => "highlight", "q" => "passage", "reader" => user.id.to_s)
        expect(query.call("everyone")).to eq("kind" => "highlight", "q" => "passage")
        expect(query.call("notes 1")).to eq("kind" => "note", "q" => "passage", "reader" => serena.id.to_s)
        expect(query.call("all 2")).to eq("q" => "passage", "reader" => serena.id.to_s)
        expect(Nokogiri::HTML(response.body).at_css("form.search-bar input[name=reader]")["value"]).to eq(serena.id.to_s)
      end

      it "lists everybody's for a reader that does not exist" do
        get annotations_path(reader: "0")

        expect(footers.size).to eq(3)
      end

      it "loads the readers once, however many annotations there are" do
        queries = lambda do
          count = 0
          counter = ->(*, payload) { count += 1 unless payload[:name] == "SCHEMA" }
          ActiveSupport::Notifications.subscribed(counter, "sql.active_record") { get annotations_path }
          count
        end
        few = queries.call
        10.times { |n| create(:annotation, book: book, device: kindle, user: [ user, serena ][n % 2], content: "Passage #{n}.") }

        expect(queries.call).to eq(few)
      end
    end

    context "with a single reader" do
      it "names nobody and offers no reader to filter by" do
        get annotations_path(reader: user.id)

        expect(footers.keys).to contain_exactly("His passage.", "A passage of nobody's.")
        expect(footers.values).to all(end_with("kindle-pw12"))
        expect(chips.keys).to eq([ "all 2", "highlights 2" ])
      end
    end
  end
end
