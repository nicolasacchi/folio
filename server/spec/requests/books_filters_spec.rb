require 'rails_helper'

RSpec.describe "Library filters", type: :request do
  let!(:user) { create(:user) }

  before do
    post session_path, params: { email_address: user.email_address, password: "password" }
  end

  let!(:old_italian) do
    create(:book, title: "Vecchio", language: "it", published_year: 1954,
      created_at: Time.zone.local(2026, 7, 1, 12))
  end
  let!(:new_english) do
    create(:book, title: "Fresh", language: "en", published_year: 2020,
      created_at: Time.zone.local(2026, 7, 10, 9))
  end

  it "filters by publication year" do
    get root_path(year: 1954)
    expect(response.body).to include("Vecchio")
    expect(response.body).not_to include("Fresh")
  end

  it "filters by language" do
    get root_path(language: "en")
    expect(response.body).to include("Fresh")
    expect(response.body).not_to include("Vecchio")
  end

  it "filters by the day a book was added" do
    get root_path(added: "2026-07-01")
    expect(response.body).to include("Vecchio")
    expect(response.body).not_to include("Fresh")
  end

  it "ignores an unparseable added date" do
    get root_path(added: "not-a-date")
    expect(response).to have_http_status(:ok)
    expect(response.body).to include("Vecchio").and include("Fresh")
  end

  describe "books that are a reader's on a Kindle (?reader=)" do
    let!(:serena) { create(:user, email_address: "serena@example.com", name: "Serena") }
    let(:device) { create(:device) }

    before do
      user.update!(name: "Nicola")
      create(:delivery, book: old_italian, device: device, owner: user, delivered_at: 1.day.ago)
      create(:delivery, book: new_english, device: device, owner: serena)
    end

    it "lists only the books with an active delivery that reader owns" do
      get root_path(reader: user.id)

      expect(response.body).to include("Vecchio")
      expect(response.body).not_to include("Fresh")
    end

    it "counts a delivery on any device, but not a removed one nor a shared one" do
      elsewhere = create(:device)
      mine_elsewhere = create(:book, title: "Altrove")
      removed = create(:book, title: "Tolto")
      shared = create(:book, title: "Comune")
      create(:delivery, book: mine_elsewhere, device: elsewhere, owner: user)
      create(:delivery, book: removed, device: device, owner: user, delivered_at: 3.days.ago, removed_at: 1.day.ago)
      create(:delivery, book: shared, device: device)

      get root_path(reader: user.id)

      expect(response.body).to include("Vecchio").and include("Altrove")
      expect(response.body).not_to include("Tolto")
      expect(response.body).not_to include("Comune")
    end

    it "works for any reader, and shows a chip that removes the filter" do
      get root_path(reader: serena.id, sort: "title")

      expect(response.body).to include("Fresh")
      expect(response.body).not_to include("Vecchio")
      expect(response.body).to include("reader: Serena ✕")
      expect(response.body).to include(%(href="/?sort=title"))
    end

    it "offers the signed-in reader's own books from the toolbar, with their number" do
      get root_path

      expect(response.body).to include("On my Kindle (1)")
      expect(response.body).to include(%(href="/?reader=#{user.id}"))
    end

    it "ignores an id that is no reader's" do
      get root_path(reader: "999999")

      expect(response.body).to include("Vecchio").and include("Fresh")
      expect(response.body).not_to include("reader:")
    end
  end

  # The pager, the chips and the filter shortcuts re-link the current page
  # with its own query string. url_for would read `host`, `protocol` and the
  # like out of those parameters and point the links somewhere else.
  describe "links back to the page, with a query string that names a host" do
    let(:hostile) { "host=evil.example&protocol=ftp&port=81&domain=evil.example&subdomain=x&only_path=false" }

    def hrefs(selector) = Nokogiri::HTML(response.body).css(selector).map { |link| link["href"] }

    it "keeps the pager on this site, the parameters carried as a plain query string" do
      stub_const("BooksController::PER_PAGE", 1)

      get "/?#{hostile}"

      expect(hrefs("nav.pager a")).to eq([ "/?domain=evil.example&host=evil.example&only_path=false&page=2&port=81&protocol=ftp&subdomain=x" ])
      expect(response.body).not_to match(%r{href="[^"]*//evil\.example})
    end

    it "keeps the filter chips, All books and On my Kindle on this site" do
      create(:user, email_address: "serena@example.com")

      get "/?#{hostile}&year=1954&category_root=fiction&page=3"

      links = hrefs("p.chips a") + hrefs(".shelves-clear a") + hrefs("a.toolbar-link")
      expect(links.size).to eq(5)
      expect(links).to all(start_with("/").and(satisfy { |href| !href.start_with?("//") }))
      expect(hrefs("a.toolbar-link")).to eq([ "/?category_root=fiction&domain=evil.example&host=evil.example&only_path=false&port=81&protocol=ftp&reader=#{user.id}&subdomain=x&year=1954" ])
      expect(hrefs("p.chips a")).to include(a_string_matching(/\A\/\?category_root=fiction&domain=evil\.example&host=evil\.example/))
      expect(response.body).not_to match(%r{href="[^"]*//evil\.example})
    end

    it "pages a smart shelf the same way" do
      shelf = create(:smart_shelf, rules: {
        "conditions" => [ { "field" => "author", "op" => "equals", "value" => old_italian.author } ]
      })
      stub_const("BooksController::PER_PAGE", 1)

      get "/smart_shelves/#{shelf.id}?#{hostile}"

      expect(hrefs("nav.pager a")).to eq([ "/smart_shelves/#{shelf.id}?domain=evil.example&host=evil.example&only_path=false&page=2&port=81&protocol=ftp&subdomain=x" ])
      expect(response.body).not_to match(%r{href="[^"]*//evil\.example})
    end
  end

  describe "search modes" do
    before do
      BookSearch.index_book!(old_italian, fulltext: "the word fresh hides in the body")
      BookSearch.index_book!(new_english)
    end

    it "defaults to title/author matching" do
      get root_path(q: "fresh")
      expect(response.body).to include("Fresh")
      expect(response.body).not_to include("Vecchio")
    end

    it "searches inside books when mode=full" do
      get root_path(q: "fresh", mode: "full")
      expect(response.body).to include("Fresh").and include("Vecchio")
    end
  end
end
