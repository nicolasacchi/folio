require "rails_helper"

RSpec.describe WebArticleJob do
  let(:site) { FakeSite.new }
  let(:serena) { create(:user, email_address: "serena@example.com", name: "Serena") }
  let(:address) { "http://coast.example.com/2026/lighthouse/week.html" }
  let(:article_html) { file_fixture("web_article.html").read }

  before do
    # Like the other specs of what Library::Ingest takes in.
    allow(Calibre).to receive(:metadata).and_return({})
    allow(Calibre).to receive(:extract_cover).and_return(false)
    site.stub(self, "coast.example.com" => [ FakeSite::PUBLIC ], "inside.example.com" => [ "192.168.1.37" ])
  end

  after { site.close }

  def picture(width, height, format = ".png") = Vips::Image.black(width, height).write_to_buffer(format)

  def publish
    site.answer("/2026/lighthouse/week.html", article_html)
    site.answer("/2026/lighthouse/pictures/lamp.png?size=large&v=2", picture(640, 480), type: "image/png")
    site.answer("/late/stairs.jpg", picture(3200, 2000, ".jpg"), type: "image/jpeg")
  end

  def ask(url = address, device: nil) = WebArticle.create!(user: serena, url: url, device: device)

  def run(web_article)
    described_class.perform_now(web_article.id)
    web_article.reload
  end

  def book_files(web_article) = ZipReader.read(web_article.book.book_files.sole.absolute_path)

  it "makes a book of the article and its pictures" do
    publish
    web_article = run(ask)

    expect(web_article).to have_attributes(status: "done", title: "A Week at the Lighthouse", site: "The Coast Letter", error: nil,
                                           final_url: address)
    file = web_article.book.book_files.sole
    expect(web_article.book.title).to eq("A Week at the Lighthouse")
    expect(file).to have_attributes(format: "epub", source: "web")
    expect(Library::Import.epub?(file.absolute_path)).to be(true)

    entries = book_files(web_article)
    package = Nokogiri::XML(entries["OEBPS/book.opf"], &:strict).remove_namespaces!
    expect(package.xpath("//metadata/*[self::title or self::creator or self::language or self::date or self::source]").map(&:text))
      .to eq([ "A Week at the Lighthouse", "Serena Bianchi", "en", address, "2026-05-03" ])
    expect(package.xpath("//manifest/item/@href").map(&:text).map { |href| "OEBPS/#{href}" })
      .to match_array(entries.keys - %w[mimetype META-INF/container.xml OEBPS/book.opf])

    chapter = Nokogiri::XML(entries["OEBPS/article.xhtml"], &:strict).remove_namespaces!
    expect(chapter.xpath("//img/@src").map(&:text)).to eq([ "images/1.png", "images/2.jpg" ])
    expect(chapter.xpath("//section/p[last()]").text).to eq("The Coast Letter: #{address}")
    # Larger than any Kindle draws, so it was made smaller.
    expect(Vips::Image.new_from_buffer(entries["OEBPS/images/2.jpg"], "").size).to eq([ 1600, 1000 ])
  end

  it "leaves the description of a picture it cannot have, and goes nowhere it should not for one" do
    site.answer("/week", article_html.sub("pictures/lamp.png?size=large&amp;v=2", "http://inside.example.com/lamp.png"))
    site.answer("/late/stairs.jpg", "<html>Not a picture</html>", type: "image/jpeg")
    web_article = run(ask("http://coast.example.com/week"))

    expect(web_article).to be_done
    chapter = book_files(web_article)["OEBPS/article.xhtml"]
    expect(chapter).to include("[The lamp]", "[The stairs]").and(satisfy { |xml| !xml.include?("<img") })
    expect(site.connections.map(&:first).uniq).to eq([ FakeSite::PUBLIC ])
  end

  it "sends the book to the Kindle that was chosen, as the reader's own" do
    publish
    kindle = create(:device, name: "Kitchen Kindle")
    create(:device, name: "Another")

    web_article = run(ask(device: kindle))

    expect(Delivery.sole).to have_attributes(book: web_article.book, device: kindle, owner: serena)
  end

  it "sends it nowhere when no Kindle was chosen" do
    publish
    create(:device)

    expect(run(ask)).to be_done
    expect(Delivery.count).to eq(0)
  end

  it "tells the reader's list at once, not by a job that waits behind this one" do
    publish
    web_article = ask
    stream = Turbo::StreamsChannel.send(:stream_name_from, [ serena, "web_articles" ])

    expect { described_class.new(web_article.id).perform_now }.to have_broadcasted_to(stream).at_least(:twice)
  end

  it "makes the book also when the list cannot be told, as the cable database is busy" do
    allow(Turbo::StreamsChannel).to receive(:broadcast_refresh_to).and_call_original
    allow(Turbo::StreamsChannel).to receive(:broadcast_refresh_to).with(serena, "web_articles", any_args)
      .and_raise(ActiveRecord::StatementTimeout, "database is locked")
    publish

    expect(run(ask)).to have_attributes(status: "done", error: nil, book: Book.sole)
  end

  it "has its pictures however long the article took to find" do
    stub_const("Library::Fetcher::DEADLINE", 2)
    allow(Library::Article).to receive(:extract).and_wrap_original { |original, page| sleep 2.1; original.call(page) }
    publish

    expect(book_files(run(ask)).keys.grep(/images/).size).to eq(2)
  end

  it "says why there is no book" do
    site.answer("/login", "<h1>Log in</h1><p>To read on, log in.</p><form><input type=password></form>")
    site.answer("/file.pdf", "%PDF", type: "application/pdf")
    site.redirect("/inside", to: "http://192.168.1.37/admin")
    site.answer("/huge", "x" * (Library::WebBook::MAX_PAGE_BYTES + 1))

    errors = %w[login gone file.pdf inside huge].index_with { |path| run(ask("http://coast.example.com/#{path}")) }

    expect(errors.values).to all(be_failed)
    expect(errors["login"].error).to eq("No article found on that page. It may need a login or a browser.")
    expect(errors["gone"].error).to include("404")
    expect(errors["file.pdf"].error).to include("application/pdf")
    expect(errors["inside"].error).to include("public web addresses")
    expect(errors["huge"].error).to include("larger than 5 MB")
    expect(Book.count).to eq(0)
  end

  it "makes the book at a second try" do
    web_article = run(ask)
    expect(web_article).to be_failed

    publish
    web_article.try_again!
    expect(run(web_article)).to have_attributes(status: "done", error: nil, book: Book.sole)
  end

  it "does not make the book twice when only the way to the Kindle failed" do
    publish
    web_article = ask(device: create(:device))
    allow(Deliveries::Request).to receive(:call).and_raise("no")
    expect { described_class.perform_now(web_article.id) }.to raise_error("no")
    expect(web_article.reload).to have_attributes(status: "failed", book: Book.sole)

    allow(Deliveries::Request).to receive(:call).and_call_original
    expect(run(web_article)).to be_done
    expect(Book.count).to eq(1)
    expect(Delivery.count).to eq(1)
  end

  it "knows a page it has under another address, and still sends that book" do
    publish
    first = run(ask)
    site.redirect("/short", to: "/2026/lighthouse/week.html")

    second = run(ask("http://coast.example.com/short", device: create(:device)))

    expect(second).to have_attributes(status: "done", book: first.book, title: "A Week at the Lighthouse")
    expect(Book.count).to eq(1)
    expect(Delivery.sole.book).to eq(first.book)
  end
end
