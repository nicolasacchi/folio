# Makes a book of the web page a WebArticle names, and sends it to the Kindle
# chosen for it.
class WebArticleJob < ApplicationJob
  queue_as :default

  def perform(web_article_id)
    web_article = WebArticle.find_by(id: web_article_id)
    # Also one that is "working": its worker was stopped, and this is the same
    # job once more.
    return if web_article.nil? || web_article.done?

    web_article.start!
    # A book from an earlier try that only did not get to the Kindle.
    book = web_article.book || Library::WebBook.call(web_article)
    if web_article.device
      Deliveries::Request.call(book: book.reload, device: web_article.device, reader: web_article.user)
    end
    web_article.finish!
  rescue Library::Fetcher::Error, Library::Article::Missing => error
    web_article.fail!(error.message)
  rescue StandardError
    # Raised again, so that it is among the failed jobs with its error.
    web_article&.fail!("Folio could not make a book of that page.")
    raise
  end
end
