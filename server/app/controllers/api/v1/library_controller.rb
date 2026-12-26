# What a program does with its books in the library.
#
# PUT /api/v1/library/:key with an EPUB as the body sends one. The key names the
# book for good, so the same key again replaces it (Library::Import).
#
# GET /api/v1/library lists every book that came this way, whoever sent it, with
# a mark that moves when the notes in it do; GET /api/v1/library/:key/notes has
# the notes. They are only ever those of the token's reader (Library::Notes).
#
# The caller is a program with an ImportToken, not a Kindle: a device token opens
# nothing here, and an import token opens nothing else.
class Api::V1::LibraryController < ActionController::API
  include AnswersBusyDatabase

  MAX_BYTES = 200.megabytes
  KEY = /\A[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\z/
  KEEP_DAYS = 1..365

  before_action :authenticate_import!

  rescue_from Library::Import::NotReplaceable do |error|
    render_error error.message, :conflict
  end

  def index
    books = Library::Notes.library(@token.user).map do |entry|
      book_facts(entry.book).merge(notes: { count: entry.count, rev: entry.rev })
    end
    render json: { books: books }
  end

  def notes
    book = Book.find_by(import_key: params[:key])
    return render_error("no such book", :not_found) unless book

    notes = Library::Notes.new(book, @token.user)
    render json: { book: book_facts(book), notes: notes.list, withheld: notes.withheld }
  end

  # category: a shelf of the taxonomy, for a book that has none. kindle=1: send
  # the book on to the reader's Kindle too. keep_days, only with kindle=1: how many
  # days after it arrived there, or was last sent, it leaves by itself.
  def update
    return render_error("the key is not a lower-case uuid", :unprocessable_content) unless KEY.match?(params[:key])

    category = params[:category].to_s.presence
    return render_error("unknown category", :unprocessable_content) unless category.nil? || shelf?(category)

    kindle = ActiveModel::Type::Boolean.new.cast(params[:kindle])
    if kindle && params.key?(:keep_days)
      keep_days = params[:keep_days].to_s[/\A\d+\z/].to_i
      unless KEEP_DAYS.cover?(keep_days)
        return render_error("keep_days is not a whole number from 1 to 365", :unprocessable_content)
      end
    end

    path = UploadsController::STASH_ROOT.join("#{SecureRandom.uuid}.epub")
    return render_error("the book is over 200 MB", :content_too_large) unless receive(path)
    return render_error("the body is not an EPUB", :unsupported_media_type) unless Library::Import.epub?(path)

    render_result Library::Import.call(path, key: params[:key], token: @token, category: category,
                                             kindle: kindle, keep_days: keep_days)
  ensure
    FileUtils.rm_f(path) if path
  end

  private

  def authenticate_import!
    @token = ImportToken.authenticate(request.authorization.to_s[/\ABearer (.+)\z/, 1])
    return render_error("unauthorized", :unauthorized) unless @token

    @token.touch_last_used!
  end

  # Writes the body to a file, in pieces, and stops one byte over the limit: the
  # length the caller announces is not believed. False when there was more.
  def receive(path)
    FileUtils.mkdir_p(path.dirname)
    IO.copy_stream(request.body, path.to_s, MAX_BYTES + 1) <= MAX_BYTES
  end

  def shelf?(category)
    Book::CATEGORY_FORMAT.match?(category) && Library::Taxonomy.known?(category)
  end

  def book_facts(book)
    { key: book.import_key, title: book.title, url: book_url(book) }
  end

  def render_error(message, status)
    render json: { error: message }, status: status
  end

  def render_result(result)
    book = result.book
    render json: {
      status: result.status,
      book: { public_id: book.public_id, title: book.title, url: book_url(book) },
      kindle: result.kindle
    }, status: result.status == :created ? :created : :ok
  end
end
