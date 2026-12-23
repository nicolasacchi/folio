# A Kindle with the catalog switched on, its token headers, and short helpers
# to build the books it reads about. Used by the Kindle catalog request specs.
# `u:` is the reader the call is made for: a query parameter, on POSTs too.
RSpec.shared_context "with a catalog device" do
  let!(:device) { create(:device, catalog_enabled: true, catalog_notes: true) }
  let(:headers) { { "X-Api-Token" => device.raw_token } }

  def json = response.parsed_body

  def screen(key = nil, headers: self.headers, **params)
    get "/api/v1/catalog/screen", params: { k: key, **params }.compact, headers: headers
  end

  def send_book(book, headers: self.headers, u: nil)
    post "/api/v1/catalog/books/#{book.public_id}/delivery#{"?u=#{u}" if u}", headers: headers
  end

  def claim_book(book, headers: self.headers, u: nil)
    post "/api/v1/catalog/books/#{book.public_id}/reader#{"?u=#{u}" if u}", headers: headers
  end

  def remove_book(book, headers: self.headers)
    post "/api/v1/catalog/books/#{book.public_id}/eviction", headers: headers
  end

  def keep_book(book, headers: self.headers)
    post "/api/v1/catalog/books/#{book.public_id}/eviction/cancel", headers: headers
  end

  # A book with a Kindle-ready file.
  def kindle_book(format: "azw3", **attributes)
    create(:book, **attributes).tap { |book| create(:book_file, book: book, format: format) }
  end

  # A book Folio holds only as an EPUB: sendable after a conversion.
  def epub_book(**attributes)
    kindle_book(format: "epub", **attributes)
  end

  # Whether the Kindle copy of every file still needs building.
  def preparation_pending(value)
    allow_any_instance_of(BookFile).to receive(:needs_preparation?).and_return(value)
  end

  def deliver(book, **attributes)
    create(:delivery, book: book, device: device, **attributes)
  end
end
