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

  describe "GET /notes/export" do
    let(:kindle) { create(:device, name: "kindle-pw12") }
    let(:book) { create(:book, title: "Città di mare", author: "Ilse Varga") }
    let!(:serena) { create(:user, email_address: "serena@example.com", name: "Serena") }

    def file = response.body.dup.force_encoding(Encoding::UTF_8)

    def rows = CSV.parse(file.delete_prefix("\uFEFF"), headers: true)

    it "writes a book's notes as Markdown: title, author, and each highlight with its note, place, date and reader" do
      create(:annotation, book: book, device: kindle, user: serena, content: "Every harbour keeps two tides.",
                          location_start: 340, location_end: 355, added_at: Time.utc(2026, 12, 10, 9))
      create(:annotation, book: book, device: kindle, user: user, kind: "note", content: "Check the dates.",
                          page: 9, location_start: 120, added_at: Time.utc(2026, 12, 11, 9))
      create(:annotation, book: create(:book, title: "The Weir"), device: kindle, content: "Of another book.")

      get export_annotations_path(book_id: book.id)

      expect(response).to have_http_status(:ok)
      expect(response.headers["Content-Type"]).to eq("text/markdown; charset=utf-8")
      expect(file).to eq(<<~MARKDOWN + "\n")
        # Città di mare

        *Ilse Varga*

        Check the dates.

        — page 9 · loc. 120 · December 11, 2026 · User

        > Every harbour keeps two tides.

        — loc. 340–355 · December 10, 2026 · Serena
      MARKDOWN
    end

    it "keeps the passage a note was written about in the web reader, and says which section it stands in" do
      create(:annotation, book: book, device: Device.web_reader!, user: user, source: "web", kind: "note",
                          content: "The pilots add eleven minutes.", note: "Why eleven?", cfi: "epubcfi(/6/14!/4/2,/1:0,/1:9)")

      get export_annotations_path(format: "csv", book_id: book.id)

      expect(rows.first.to_h).to include("Kind" => "note", "Highlight" => "The pilots add eleven minutes.",
                                         "Note" => "Why eleven?", "Location" => "section 7", "Reader" => "User")
    end

    it "shows a passage as it was written, whatever it means to Markdown" do
      create(:annotation, book: book, device: kindle, location_start: 1, added_at: nil,
                          content: "# 1 *star* <b>\n- a_b\n\n1986. It began.")

      get export_annotations_path(format: "md", book_id: book.id)

      expect(file).to include("> \\# 1 \\*star\\* \\<b\\>  \n> \\- a\\_b\n>\n> 1986\\. It began.\n\n— loc. 1\n")
    end

    it "writes CSV a spreadsheet reads as UTF-8 text, with no cell that is a formula" do
      create(:annotation, book: book, device: kindle, user: serena, location_start: 1, added_at: Time.utc(2026, 12, 10),
                          content: "=HYPERLINK(\"https://evil.example\")", note: "+1, \"quoted\"\nsecond line")
      create(:annotation, book: nil, device: kindle, raw_title: "@Loose", raw_author: "-Nobody", content: "Plain = fine.",
                          added_at: nil)

      get export_annotations_path(format: "csv")

      expect(response.headers["Content-Type"]).to eq("text/csv; charset=utf-8")
      expect(response.body.b).to start_with("\xEF\xBB\xBFBook,Author,Kind,Highlight,Note,Location,Date,Reader\n".b)
      loose, bound = rows.map(&:fields)
      expect(loose).to eq([ "'@Loose", "'-Nobody", "highlight", "Plain = fine.", nil, nil, nil, nil ])
      expect(bound).to eq([ "Città di mare", "Ilse Varga", "highlight", "'=HYPERLINK(\"https://evil.example\")",
                            "'+1, \"quoted\"\nsecond line", "loc. 1", "2026-12-10", "Serena" ])
    end

    it "holds everything the Notes page lists for a reader, all pages of it, book by book in reading order" do
      stub_const("Annotations::Export::BATCH", 2)
      weir = create(:book, title: "the weir")
      [ 30, 10, 20 ].each do |location|
        create(:annotation, book: weir, device: kindle, user: serena, content: "Weir #{location}", location_start: location)
        create(:annotation, book: book, device: kindle, user: serena, content: "Città #{location}", location_start: location)
      end
      create(:annotation, book: book, device: kindle, user: user, content: "His.")
      create(:annotation, book: book, device: kindle, user: serena, kind: "bookmark", content: nil)

      get export_annotations_path(format: "csv", reader: serena.id)
      expect(rows.map { |row| row["Highlight"] })
        .to eq([ "Città 10", "Città 20", "Città 30", "Weir 10", "Weir 20", "Weir 30" ])

      get export_annotations_path(reader: serena.id)
      expect(file.scan(/^# .*/)).to eq([ "# Città di mare", "# the weir" ])

      get export_annotations_path(format: "csv", reader: serena.id, q: "weir 2")
      expect(rows.map { |row| row["Highlight"] }).to eq([ "Weir 20" ])
    end

    it "names the file after the book and the reader, in any script" do
      create(:annotation, book: book, device: kindle)
      name = lambda do
        disposition = response.headers["Content-Disposition"]
        expect(disposition).to start_with("attachment;")
        URI.decode_www_form_component(disposition[/filename\*=UTF-8''(\S+)/, 1])
      end

      get export_annotations_path(book_id: book.id, reader: serena.id)
      expect(name.call).to eq("notes-città-di-mare-serena-#{Date.current.iso8601}.md")

      book.update!(title: "../Война и мир: \"1\"")
      get export_annotations_path(format: "csv", book_id: book.id)
      expect(name.call).to eq("notes-война-и-мир-1-#{Date.current.iso8601}.csv")
    end

    it "is linked where the notes are shown, with what the page is narrowed to" do
      create(:annotation, book: book, device: kindle, user: serena)
      links = -> { Nokogiri::HTML(response.body).css("a").map { |link| link["href"] }.grep(%r{\A/notes/export}) }

      get annotations_path(reader: serena.id, kind: "highlight", q: "passage")
      expect(links.call).to eq(
        %w[md csv].map { |format| "/notes/export.#{format}?kind=highlight&q=passage&reader=#{serena.id}" }
      )

      get book_path(book)
      expect(links.call).to eq(%w[md csv].map { |format| "/notes/export.#{format}?book_id=#{book.id}" })
    end

    it "is 404 for a book that does not exist, and needs a signed-in reader like the page" do
      get export_annotations_path(book_id: 0)
      expect(response).to have_http_status(:not_found)

      delete session_path
      get export_annotations_path(format: "csv")
      expect(response).to redirect_to(new_session_path)
    end

    it "reads a long list in batches, never all of its texts at once" do
      stub_const("Annotations::Export::BATCH", 5)
      20.times { |n| create(:annotation, book: book, device: kindle, user: serena, content: "Passage #{n}") }
      loaded = []
      counter = ->(*, payload) { loaded << payload[:record_count] if payload[:class_name] == "Annotation" }

      ActiveSupport::Notifications.subscribed(counter, "instantiation.active_record") do
        get export_annotations_path(format: "csv")
      end

      expect(loaded).to eq([ 5, 5, 5, 5 ])
      expect(rows.size).to eq(20)
    end
  end
end
