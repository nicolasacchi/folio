class Book < ApplicationRecord
  # Formats the stock Kindle reader opens directly, in delivery preference
  # order. EPUB is not on this list on purpose: firmware 5.x cannot open it.
  KINDLE_FORMATS = %w[azw3 kfx azw mobi prc txt pdf].freeze

  # Formats the in-browser reader (foliate-js) can open, in preference
  # order — richest/most-reflowable first. PDF is last: foliate-js renders
  # it via a vendored pdf.js wrapper rather than reflowing text, so it's a
  # last resort rather than a peer of the reflowable formats. KFX is
  # deliberately excluded — it's a proprietary Amazon container foliate-js
  # cannot parse.
  READABLE_FORMATS = %w[epub azw3 azw mobi prc fb2 cbz txt pdf].freeze

  # Progress percent above which a book counts as "finished" rather than
  # "currently reading". The one threshold for all of Folio: the shelves,
  # smart shelves, reading history and removal suggestions use this constant,
  # and kindled's Folio Home has the same number (FINISHED_ABOVE in
  # kindled/src/home_page.rs).
  READING_FINISHED_THRESHOLD = 96

  has_many :book_files, dependent: :destroy
  has_many :conversions, dependent: :destroy
  has_many :reading_states, dependent: :destroy
  has_many :reading_samples, dependent: :delete_all
  has_many :deliveries, dependent: :destroy
  has_many :annotations, dependent: :nullify
  has_many :reader_positions, dependent: :destroy
  has_many :vocab_entries, dependent: :nullify
  # What parents said about the book for a child (see ChildCatalog).
  has_many :child_books, dependent: :delete_all

  # Assigned eagerly (not at validation) because the storage path of an
  # about-to-be-ingested file already depends on it.
  after_initialize :assign_public_id, if: :new_record?

  validates :public_id, presence: true, uniqueness: true
  validates :title, presence: true
  # "category" or "category/subcategory", lowercase kebab keys from
  # docs/library-taxonomy.yml; nil/blank means uncategorized (uploads with
  # no scan path). "_inbox" is a valid single segment.
  CATEGORY_FORMAT = %r{\A[a-z0-9_]+(?:/[a-z0-9_]+)?\z}
  validates :category, format: { with: CATEGORY_FORMAT }, allow_blank: true

  # File-less catalog entries (see #external_entry?): suggestions offered for
  # the free-text store field. "other" is a suggestion only; any text is valid.
  STORES = [ "Amazon Kindle", "Kobo", "Google Play", "Apple Books", "IBS", "Feltrinelli", "Mondadori Store", "other" ].freeze
  EXTERNAL_URL_MAX = 2000
  EXTERNAL_HINT_MAX = 500

  before_validation :normalize_external_fields
  validates :external_url, length: { maximum: EXTERNAL_URL_MAX }
  validate :external_url_is_http
  validates :drm_free_hint, length: { maximum: EXTERNAL_HINT_MAX }
  validates :store, length: { maximum: 100 }
  validate :external_entry_not_duplicated, if: :external_entry?, unless: :skip_external_duplicate_check

  # Set by the bulk importer, which checks its own preloaded key set instead
  # of one query per row.
  attr_accessor :skip_external_duplicate_check

  # The shelf's external / DRM-free counts live in the 10-minute
  # "library_stats" cache; adding, importing, converting or removing an
  # external entry must show up at once.
  after_commit :expire_library_stats,
    if: -> { self[:external_entry] || saved_change_to_external_entry? || saved_change_to_drm_free_available? }

  scope :external_entries, -> { where(external_entry: true) }
  # Books an external entry can collide with: current entries plus books
  # that started as one (uploading the file clears the flag but the store
  # facts stay on the row).
  scope :external_origin, -> { where(external_entry: true).or(where.not(store: [ nil, "" ])) }
  scope :drm_free_downloadable, -> { external_entries.where(drm_free_available: true) }
  scope :in_category, ->(category) { where(category: category) }
  scope :in_category_root, ->(root) { where("category = ? OR category LIKE ?", root, "#{sanitize_sql_like(root)}/%") }

  after_destroy :remove_artifacts

  # A newly ingested book (background upload, scan discovery) refreshes any
  # open library index in place — books/index.html.erb subscribes via
  # turbo_stream_from "books", and the layout morphs (turbo_refreshes_with
  # method: :morph), so a background import just appears on the shelf.
  # Create-only on purpose: a rescan updates thousands of existing rows,
  # and per-update refreshes would flood Solid Queue with refresh jobs that
  # change nothing the reader is looking at.
  after_create_commit { broadcast_refresh_to "books" }

  SearchHit = Struct.new(:book, :snippet, :rank)

  # FTS5-ranked search. Returns SearchHit structs so views can show the
  # matching fulltext snippet next to each book.
  #
  # within: a relation of the only books to look among (nil: all of them).
  def self.search(query, scope: :all, marks: :html, within: nil)
    hits = BookSearch.search(query, scope: scope, marks: marks, book_ids: within&.pluck(:id))
    books = where(id: hits.map { |hit| hit[:book_id] }).index_by(&:id)
    hits.filter_map do |hit|
      book = books[hit[:book_id]]
      SearchHit.new(book, hit[:snippet], hit[:rank]) if book
    end
  end

  # A catalog entry for a book the owner has elsewhere (a store's own
  # reader), with no file Folio holds: it exists without book_files on
  # purpose. Everything that needs a file (reader, conversions, Kindle queue,
  # OCR, full-text, merge, scans) must skip these; uploading a real file
  # clears the flag (Library::Ingest) and the book becomes a normal one.
  # `external_entry` is the flag; the predicate is the question every caller
  # asks, so it also covers a (transient) flagged book that already holds a file.
  def external_entry?
    super && book_files.none?
  end

  # Key two external entries are "the same" on: normalized title+author+store.
  def self.external_key(title, author, store)
    [ title, author, store ].map { |value| value.to_s.squish.downcase }
  end

  # Every external entry's key (and that of books that started as one), for callers that check many candidates.
  def self.external_keys
    external_origin.pluck(:title, :author, :store).to_set { |row| external_key(*row) }
  end

  # "Open in Kobo" / "Open in the store" for the link to the store's reader.
  def open_in_label
    name = store.to_s.strip
    name = "the store" if name.blank? || name.casecmp?("other")
    "Open in #{name}"
  end

  # Files Folio may act on (deliver, convert, read, index): available and not
  # DRM-protected. A protected file stays in the library and can be
  # downloaded as-is, but is invisible to every picker below.
  def usable_files
    book_files.select { |file| file.available? && !file.drm_protected? }
  end

  def usable_file_for(format)
    usable_files.find { |file| file.format == format }
  end

  def drm_protected_files
    book_files.select(&:drm_protected?)
  end

  # Protected files are all there is to work with: nothing the reader, a
  # conversion or a device can use.
  def drm_only?
    drm_protected_files.any? && usable_files.none?
  end

  # Nothing can be sent to a Kindle because of DRM: no deliverable file and
  # nothing a conversion could start from (a mixed book with a usable file
  # keeps working through it).
  def kindle_blocked_by_drm?
    drm_protected_files.any? && kindle_file.nil? &&
      (kindle_conversion_target.nil? || conversion_source_for(kindle_conversion_target).nil?)
  end

  # The format an automatic "make it Kindle-readable" conversion produces: a
  # joint MOBI, or AZW3 when a MOBI file already occupies the slot (a book
  # holds one file per format, so a second MOBI could never be stored). nil
  # when both slots are taken.
  def kindle_conversion_target
    %w[mobi azw3].find { |target| book_files.none? { |file| file.format == target } }
  end

  # The file a conversion to `target` would read from: richest usable format
  # first, never a protected one and never one Calibre cannot read (KFX).
  # preference lets a caller narrow the candidate formats.
  def conversion_source_for(target, preference: Conversion::SOURCE_PREFERENCE)
    # One file per format: a result could never be stored next to an
    # existing file of the target format (protected or not).
    return nil if book_files.any? { |file| file.format == target }

    by_format = usable_files.index_by(&:format)
    preference.filter_map { |format| format == target ? nil : by_format[format] }.first
  end

  # Why no conversion can start for this book, for a plain message; nil when
  # a source exists.
  def conversion_blocker(target)
    return nil if conversion_source_for(target)

    taken = book_files.find { |file| file.format == target }
    if external_entry?
      "This is an external book: Folio holds no file for it."
    elsif taken&.drm_protected?
      "This book's #{target.upcase} file is DRM-protected, so a converted #{target.upcase} cannot be added next to it."
    elsif taken
      "Book already has a #{target.upcase} file."
    elsif drm_protected_files.any?
      "This book's only file is DRM-protected. Folio does not convert, read or send protected files."
    elsif usable_files.any? { |file| file.format == "kfx" }
      "KFX files cannot be converted (Calibre has no KFX input)."
    else
      "No convertible source file."
    end
  end

  def kindle_file
    by_format = usable_files.index_by(&:format)
    KINDLE_FORMATS.each do |format|
      file = by_format[format]
      return file if file
    end
    nil
  end

  # The protected counterpart of #kindle_file: only ever used to NAME what a
  # past delivery put on a device (so it can still be removed) and to size
  # it - never to read, prepare or send it.
  def protected_kindle_file
    by_format = book_files.select { |file| file.available? && file.drm_protected? }.index_by(&:format)
    KINDLE_FORMATS.each do |format|
      file = by_format[format]
      return file if file
    end
    nil
  end

  def file_for(format)
    book_files.find_by(format: format)
  end

  # The scanned PDF an OCR run (Library::Ocr / OcrBookJob) would work
  # from, or nil when there's nothing eligible — used by
  # ConversionsController's kind=ocr guard and the (later) OCR button.
  def ocr_candidate_file
    usable_file_for("pdf")
  end

  # The pdf book_file a "text only" companion (see Library::TextCompanion,
  # TextCompanionJob) can be built from — gated on it being the book's
  # actual Kindle-delivery file (see KINDLE_FORMATS): a richer format
  # already reflows on its own, so the text variant only matters for a
  # scanned pdf. Used by BooksController's build_text action, the (later)
  # UI gating, and DeliveriesController's variant=text handling.
  def text_companion_source_file
    file = kindle_file
    file if file&.format == "pdf"
  end

  # Queues Library::TextCompanion's build for this book (see
  # TextCompanionJob), mirroring ConversionsController#create_ocr's
  # shape/guards: a no-op when there's no eligible pdf or a build is
  # already active — returns nil for the former, the (existing or freshly
  # queued) Conversion otherwise. engine: "layer" (the default, fast
  # pdftotext-off-the-text-layer path) also no-ops once the text variant is
  # already usable — nothing to do. engine: "deep" deliberately SKIPS that
  # usable check: it's the point of the deep-OCR rebuild button (see
  # BooksController#build_text) that it *replaces* an already-usable
  # companion someone found wrong, not just fills a gap — but every other
  # guard still applies, including "don't queue a second build" below.
  #
  # The active-conversion guard is scoped by target_format, not kind:
  # index_conversions_on_active_book_target is UNIQUE(book_id,
  # target_format) across every kind, and the pre-existing "Convert to"
  # button (ConversionsController#create) can queue a plain kind:"calibre"
  # target_format:"txt" conversion for this same book_file. Scoping by
  # kind alone would miss that row and crash create! with
  # ActiveRecord::RecordNotUnique; rescuing it too is defense in depth
  # against the inherent check-then-insert race.
  def queue_text_companion!(engine: "layer")
    source = text_companion_source_file
    return nil unless source
    return nil if engine != "deep" && source.text_kindle_usable?

    active = conversions.active.find_by(target_format: "txt")
    return active if active

    conversion = conversions.create!(book_file: source, target_format: "txt", kind: "text")
    TextCompanionJob.perform_later(conversion.id, engine)
    conversion
  rescue ActiveRecord::RecordNotUnique
    conversions.active.find_by(target_format: "txt")
  end

  # Best format for the in-browser reader, see READABLE_FORMATS.
  def readable_file
    by_format = usable_files.index_by(&:format)
    READABLE_FORMATS.each do |format|
      file = by_format[format]
      return file if file
    end
    nil
  end

  def formats
    book_files.order(:format).pluck(:format)
  end

  # Flags a book for the shelf badge: some conversion attempt failed and
  # nothing Kindle-ready ever landed — i.e. there's genuinely no
  # deliverable file to fall back on. A book that failed one target but
  # still has a good file from another isn't flagged (kindle_file wins).
  # Reads off already-loaded book_files/conversions (see
  # BooksController#index's .includes(:book_files, :conversions)) so this
  # never issues a query of its own when called across a shelf of books.
  def conversion_failed_without_deliverable?
    # A refusal (or an old failure) on a DRM-protected file is not a
    # conversion problem: the file is deliberately left alone.
    protected_ids = book_files.select(&:drm_protected?).map(&:id)
    conversions.any? { |c| c.failed? && c.error != Conversion::DRM_REFUSAL && protected_ids.exclude?(c.book_file_id) } &&
      kindle_file.nil?
  end

  # The newest state of one reader across devices (user: nil is nobody's):
  # a bookmark is a reader's own, so a Kindle is never offered another
  # reader's, however new.
  #
  # for_device: the Kindle about to be offered the state. The bundle the
  # web reader writes back (Reader::KindleWriteback) is server-rewritten
  # sidecar data, so only a device that opted in to reader_writeback is
  # ever offered it; every other device sees physical-device states only.
  def latest_reading_state(user:, for_device: nil)
    scope = reading_states.where(user_id: user&.id)
    scope = scope.where.not(device_id: Device.web.select(:id)) if for_device && !for_device.reader_writeback?
    scope.order(content_mtime: :desc).first
  end

  # Books someone is in the middle of, freshest activity first. "Finished"
  # (~>96%) drops off the shelf; books with unparseable progress stay (the
  # content_mtime signal alone still means "recently opened"). Household-wide
  # (the newest state of a book, whoever read it) unless +among+ narrows the
  # states that count.
  def self.currently_reading(limit: 12, among: ReadingState.all)
    latest = among.select("book_id, MAX(content_mtime) AS content_mtime")
      .group(:book_id).order("content_mtime DESC").limit(limit * 2)
    states = among.where(book_id: latest.map(&:book_id)).includes(:device)
      .group_by(&:book_id)
    books = where(id: states.keys).index_by(&:id)
    latest.filter_map { |row|
      book = books[row.book_id]
      next unless book
      state = states[row.book_id].max_by(&:content_mtime)
      next if state.progress_percent && state.progress_percent > READING_FINISHED_THRESHOLD
      [ book, state ]
    }.first(limit)
  end

  # Unified "Keep reading" rail: merge the signed-in user's unfinished web
  # ReaderPositions with what they are reading on the Kindles (their own
  # states and nobody's, never another reader's bookmark), dedupe by book
  # (most recent activity wins), cap at limit. Returns [[book, entry], ...]
  # where entry responds to progress_percent / activity_at / source_label.
  KeepReadingEntry = Struct.new(:progress_percent, :activity_at, :source_label, keyword_init: true)

  def self.keep_reading_for(user, limit: 10)
    by_book = {}

    on_kindles = user ? ReadingState.where(user_id: [ nil, user.id ]) : ReadingState.all
    currently_reading(limit: limit * 2, among: on_kindles).each do |book, state|
      by_book[book.id] = {
        book: book,
        at: state.content_mtime,
        entry: KeepReadingEntry.new(
          progress_percent: state.progress_percent,
          activity_at: state.content_mtime,
          source_label: state.device.name
        )
      }
    end

    if user
      user.reader_positions.includes(book: :book_files)
        .where("percent IS NULL OR percent <= ?", READING_FINISHED_THRESHOLD)
        .order(updated_at: :desc)
        .limit(limit * 2)
        .each do |pos|
          existing = by_book[pos.book_id]
          next if existing && existing[:at] >= pos.updated_at

          by_book[pos.book_id] = {
            book: pos.book,
            at: pos.updated_at,
            entry: KeepReadingEntry.new(
              progress_percent: pos.percent,
              activity_at: pos.updated_at,
              source_label: "Web"
            )
          }
        end
    end

    by_book.values
      .sort_by { |row| row[:at] }
      .reverse
      .first(limit)
      .map { |row| [ row[:book], row[:entry] ] }
  end

  def cover_path
    Library.cover_path(self)
  end

  def cover?
    File.exist?(cover_path)
  end

  def display_author
    author.presence || "Unknown author"
  end

  def category_parts
    category.to_s.split("/", 2)
  end

  def category_root
    category_parts.first
  end

  def display_category
    category.presence || "Uncategorized"
  end

  private

  def normalize_external_fields
    %i[store external_url drm_free_hint note].each do |name|
      value = self[name]
      self[name] = value.to_s.strip.presence if value.is_a?(String)
    end
    return unless self[:external_entry]

    self.title = title.squish if title
    self.author = author.to_s.squish.presence
    self.store = store.squish if store
  end

  def expire_library_stats
    Rails.cache.delete("library_stats")
  end

  def external_url_is_http
    return if external_url.blank?

    uri = URI.parse(external_url)
    valid = uri.is_a?(URI::HTTP) && uri.host.present? && %w[http https].include?(uri.scheme.to_s.downcase)
    errors.add(:external_url, "must be a web address starting with http:// or https://") unless valid
  rescue URI::InvalidURIError
    errors.add(:external_url, "must be a web address starting with http:// or https://")
  end

  def external_entry_not_duplicated
    return unless new_record? || will_save_change_to_title? || will_save_change_to_author? ||
                  will_save_change_to_store? || will_save_change_to_external_entry?

    mine = self.class.external_key(title, author, store)
    others = self.class.external_origin.where.not(id: id).where("lower(title) = lower(?)", title.to_s)
      .pluck(:title, :author, :store)
    # The SQL narrows by title (ASCII-case-insensitive); the final comparison
    # is Unicode-aware.
    return unless others.any? { |row| self.class.external_key(*row) == mine }

    errors.add(:base, "This external book (same title, author and store) is already in the catalog.")
  end

  def assign_public_id
    self.public_id ||= SecureRandom.hex(10)
  end

  def remove_artifacts
    BookSearch.remove_book!(id)
    Library::Embeddings.remove_book!(id)
    Library.remove_book_artifacts(self)
  end
end
