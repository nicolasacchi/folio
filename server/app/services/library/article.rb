# The article of a web page: what a reader came for, without the menus, the
# advertising and the rest (Readability finds it), in the few elements an EPUB
# and a Kindle do something with (Library::ArticleMarkup).
#
# title and author are never nil: a page without an author has the site for one.
# byline is the person alone, or nil. published_on is a Date or nil, language a
# tag like "it" or "en-GB", or "und"; right_to_left as in Arabic or Hebrew. body
# is an element of an XML document, whose pictures still have their web
# addresses.
Library::Article = Data.define(:url, :title, :byline, :site, :published_on, :language, :right_to_left, :summary, :body) do
  def author = byline || site
end

class Library::Article
  # The page has none that Folio can find.
  class Missing < StandardError; end

  MISSING = "No article found on that page. It may need a login or a browser.".freeze
  TOO_COMPLICATED = "That page is too complicated to make a book of.".freeze

  # page: the Library::Fetcher::Response with the HTML.
  def self.extract(page)
    found = Library::ArticleProcess.call(page) or raise Missing, MISSING
    published_on = found["published_on"] && Date.iso8601(found["published_on"])
    body = Nokogiri::XML(found["body"], &:strict).root
    new(**found.symbolize_keys, published_on: published_on, body: body)
  rescue Library::ArticleProcess::Failed, Nokogiri::XML::SyntaxError => error
    Rails.logger.warn("[web_article] #{page.url} is too complicated: #{error.message}")
    raise Missing, TOO_COMPLICATED
  end
end
