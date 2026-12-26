# Takes an EPUB another program sends under a key of its own
# (Api::V1::LibraryController). A key Folio does not know becomes a new book; a
# known one is a new version of its book, whose EPUB is replaced and whose
# Kindle copy is made again. The book itself stays: reading places, notes,
# deliveries, and whatever somebody corrected in Folio.
class Library::Import
  # The book of this key has no EPUB that could be written over. The message is
  # for the person who sent it.
  class NotReplaceable < StandardError; end

  # status: :created, :updated or :unchanged. kindle: nil when it was not asked
  # for, else { status: "queued" | "already" | "none", device: name or nil }, with
  # keep_days: when the book is there for that many days only.
  Result = Struct.new(:status, :book, :kindle, keyword_init: true)

  EPUB_TYPE = "application/epub+zip".freeze
  # Only the format counts: the title is read from the EPUB, and this is what a
  # book without one is called.
  FILE_NAME = "Untitled.epub".freeze
  LOCK_PATH = Rails.root.join("tmp", "library-import.lock")

  # token: the ImportToken of the sender. category: only for a book without one.
  # kindle: also send the book to the reader's Kindle. keep_days: how many days
  # it stays there, nil for good.
  def self.call(path, key:, token:, category: nil, kindle: false, keep_days: nil)
    new(path, key: key, token: token, category: category, kindle: kindle, keep_days: keep_days).call
  end

  # An EPUB is a zip whose first entry, stored as it is, is `mimetype` with the
  # type of an EPUB in it.
  def self.epub?(path)
    File.open(path, "rb") do |io|
      header = io.read(30)
      return false unless header&.bytesize == 30

      signature, method, name_length, extra_length = header.unpack("a4x4vx16vv")
      return false unless signature == "PK\x03\x04" && method.zero? && io.read(name_length) == "mimetype"

      io.seek(extra_length, IO::SEEK_CUR)
      io.read(EPUB_TYPE.bytesize) == EPUB_TYPE
    end
  end

  def initialize(path, key:, token:, category:, kindle:, keep_days:)
    @path = path
    @key = key
    @token = token
    @category = category
    @kindle = kindle
    @keep_days = keep_days
  end

  def call
    status, book = one_at_a_time { take_in }
    Result.new(status: status, book: book, kindle: (send_to_kindle(book) if @kindle))
  end

  private

  # Two requests for one key must not make two books, nor write over the same
  # file together.
  def one_at_a_time
    File.open(LOCK_PATH, File::RDWR | File::CREAT) do |lock|
      lock.flock(File::LOCK_EX)
      yield
    end
  end

  def take_in
    book = Book.find_by(import_key: @key)
    book ? replace(book) : create
  end

  def create
    ingested = Library::Ingest.call(@path, original_filename: FILE_NAME, source: "import", category: @category)
    book = ingested.book
    # The library has these very bytes already. That book takes the key when its
    # file is Folio's own and nobody else sends it; a later version replaces it.
    if ingested.duplicate?
      book.update!(import_key: @key) unless ingested.book_file.external? || book.import_key
      return [ :unchanged, book ]
    end

    book.update!(import_key: @key)
    [ :created, book ]
  end

  # The file comes last: a request that stops halfway is sent again, and does
  # everything again as long as the old file is still the book's.
  def replace(book)
    file = book.file_for("epub")
    if file&.sha256 == Library.sha256(@path)
      refresh_kindle_copy(book, file)
      return [ :unchanged, book ]
    end
    refuse_unless_replaceable!(book, file)

    changes = metadata_changes(book, file)
    changes[:category] = @category if @category && book.category.blank?
    book.update!(changes)
    replace_cover(book)
    file.replace_content!(@path)
    file.inspect_drm!

    # Metadata and text live in the search index and the semantic vectors too.
    IndexBookJob.perform_later(book.id)
    EmbedBookJob.perform_later(book.id) if Library::Embeddings.available?
    refresh_kindle_copy(book, file)
    [ :updated, book ]
  end

  def refuse_unless_replaceable!(book, file)
    reason =
      if file.nil? || !file.available? || !File.exist?(file.absolute_path)
        "its EPUB is gone. Delete the book in Folio and send it again."
      elsif file.external?
        "its EPUB lies in a folder Folio only reads."
      elsif file.drm_protected?
        "its EPUB is DRM-protected."
      end
    raise NotReplaceable, "“#{book.title}” cannot be replaced: #{reason}" if reason
  end

  # What the new file says, for each field where the book still has what the old
  # file said. Any other value was put there in Folio, by hand or from a
  # catalog, and stays.
  def metadata_changes(book, file)
    old = described(file.absolute_path)
    described(@path).select { |name, _value| comparable(book[name]) == comparable(old[name]) }
  rescue Calibre::Error => error
    Rails.logger.warn("import: the metadata of #{book.public_id} stays as it is: #{error.message}")
    {}
  end

  def described(path)
    Library::Ingest.book_attributes(Calibre.metadata(path), FILE_NAME)
  end

  # Saving the edit page turns a missing value into "" and line ends into CRLF,
  # which is nobody's correction.
  def comparable(value)
    value.is_a?(String) ? value.gsub("\r\n", "\n").strip.presence : value
  end

  # The thumbnails and the Home covers are made again by themselves when the
  # cover is newer than they are.
  def replace_cover(book)
    FileUtils.mkdir_p(Library.covers_root)
    staging = Library.covers_root.join("staging-#{book.public_id}.jpg")
    File.rename(staging, book.cover_path) if Calibre.extract_cover(@path, staging)
  ensure
    FileUtils.rm_f(staging) if staging
  end

  # Also for an unchanged file, in case the request that brought it stopped
  # before this. A book that never got a Kindle copy gets its first one.
  def refresh_kindle_copy(book, file)
    Library::Reconversion.call(file)
    book.reload
    EnsureKindleFormatJob.perform_later(book.id) unless book.kindle_file || book.drm_only?
  end

  def send_to_kindle(book)
    device = @token.user.default_kindle
    if device
      sent = Deliveries::Request.call(book: book.reload, device: device, reader: @token.user, keep_days: @keep_days)
    end
    return { status: "none", device: nil } if sent.nil? || sent.refused?

    answer = { status: sent.queued? ? "queued" : "already", device: device.name }
    answer[:keep_days] = @keep_days if @keep_days
    answer
  end
end
