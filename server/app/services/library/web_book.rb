# Makes a book of the page a WebArticle names: fetches it, takes the article
# out of it, and puts that and its pictures into an EPUB that Library::Ingest
# takes in like an uploaded one.
class Library::WebBook
  MAX_PAGE_BYTES = 5.megabytes
  HTML = %w[text/html application/xhtml+xml].freeze

  # The Book. A page that was asked for under another address (it redirects
  # here) is the book it is already. Raises Library::Fetcher::Error and
  # Library::Article::Missing, whose messages are for the reader.
  def self.call(web_article) = new(web_article).call

  def initialize(web_article)
    @web_article = web_article
  end

  def call
    fetcher = Library::Fetcher.new
    page = fetcher.get(@web_article.url, limit: MAX_PAGE_BYTES, types: HTML)
    @web_article.update!(final_url: page.url)
    if (same = WebArticle.made_from(page.url, user: @web_article.user))
      @web_article.update!(book: same.book, title: same.title, site: same.site)
      return same.book
    end

    # On a busy machine that takes the time the pictures need.
    article = fetcher.pause { Library::Article.extract(page) }
    pictures = Library::ArticlePictures.new(fetcher).call(article.body)
    book = take_in(article, pictures)
    @web_article.update!(book: book, title: article.title, site: article.site)
    book
  end

  private

  def take_in(article, pictures)
    name = "#{Library.sanitize_filename(article.title)}.epub"
    Dir.mktmpdir("web-book") do |dir|
      path = File.join(dir, "article.epub")
      Library::ArticleEpub.write(path, article, pictures)
      Library::Ingest.call(path, original_filename: name, source: "web").book
    end
  end
end
