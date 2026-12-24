class Conversion < ApplicationRecord
  STATUSES = %w[pending running completed failed].freeze

  # "calibre" is a normal ebook-convert format conversion (source format !=
  # target_format). "ocr" is a Library::Ocr run over a scanned PDF, which
  # is pdf -> pdf (a text-layer companion, not a new format) — see
  # #target_differs_from_source and OcrBookJob. "text" is a
  # Library::TextCompanion build (pdf -> a plain-text reflow + its Kindle
  # AZW3, both companions of the source row rather than new book_files
  # rows) — see TextCompanionJob.
  KINDS = %w[calibre ocr text].freeze

  # Targets Calibre can produce without extra plugins. KFX is neither a
  # target nor a source (see UNCONVERTIBLE_SOURCE_FORMATS).
  TARGET_FORMATS = %w[epub azw3 mobi pdf txt docx].freeze

  # Targets the "Convert to" buttons on the book page offer, and the only
  # ones ConversionsController#create accepts from a user-submitted request
  # (see books/show.html.erb and ConversionsController) — TARGET_FORMATS
  # minus "txt". ebook-convert cannot reliably produce a usable plain-text
  # reflow (it silently emits a 0-byte file when the source is an OCR'd
  # scan — see ConvertBookJob::MIN_OUTPUT_SIZE and the book 39589 /
  # Conversion #7941 incident it guards against); Library::TextCompanion +
  # TextCompanionJob (BooksController#build_text) is the supported reflow
  # path now. "txt" stays in TARGET_FORMATS itself so existing conversion
  # rows and the validation above keep working.
  OFFERED_TARGET_FORMATS = TARGET_FORMATS - %w[txt]

  # Stock Calibre cannot read KFX (checked on 9.19.0, whose Plumber raises
  # "No plugin to handle input format: kfx"; production's 6.13.0 is not
  # confirmed, and Calibre.run classifies that failure as permanent either
  # way - see Calibre::UnsupportedInput), so every conversion from one fails. A KFX is never offered as a
  # source; a KFX-only book is simply "cannot be converted".
  UNCONVERTIBLE_SOURCE_FORMATS = %w[kfx].freeze

  # Richest formats first: converting from these loses the least. Shared by
  # ConversionsController (explicit user-picked target), ReaderController
  # (auto-queued epub conversion when a book has no browser-readable file),
  # and EnsureKindleFormatJob (filtered down to non-Kindle-native formats —
  # see CONVERSION_SOURCE_PREFERENCE there).
  SOURCE_PREFERENCE = %w[epub azw3 mobi azw fb2 docx html htmlz odt rtf lit pdf cbz cbr djvu txt].freeze

  # Outcome recorded (instead of running Calibre) when a conversion is asked
  # of a DRM-protected file. Deterministic, so never retried.
  DRM_REFUSAL = "Not converted: the source file is DRM-protected. Folio does not convert, read or process protected files.".freeze
  # Stored message prefix of a conversion Calibre cannot do at all: no input
  # plugin for the source format (Calibre::UnsupportedInput).
  UNSUPPORTED_INPUT_ERROR = "Calibre cannot read ".freeze
  # Error stamped by .sweep_stuck!; a worker crash says nothing about the
  # file, so it does not count as a deterministic failure (see .failed_before?).
  TIMEOUT_ERROR = "conversion timed out (worker stopped)".freeze

  # A conversion realistically finishes in minutes. A "running" row older
  # than this almost certainly means its worker crashed or was killed
  # mid-job — left alone it would wedge EnsureKindleFormatJob's active-scope
  # guard on that book forever. See Conversion.sweep_stuck!.
  STUCK_AFTER = 1.hour

  belongs_to :book
  belongs_to :book_file # source file

  validates :target_format, inclusion: { in: TARGET_FORMATS }
  validates :status, inclusion: { in: STATUSES }
  validates :kind, inclusion: { in: KINDS }
  validate :target_differs_from_source

  before_validation :stamp_source_sha256, on: :create

  scope :active, -> { where(status: %w[pending running]) }

  # The book page follows conversion progress live.
  broadcasts_refreshes_to :book

  STATUSES.each do |name|
    define_method("#{name}?") { status == name }
  end

  def ocr?
    kind == "ocr"
  end

  def text?
    kind == "text"
  end

  # True when an identical conversion — same source bytes (sha256), same
  # target and kind — already failed for a reason about the file. Automatic
  # entry points (reader page loads and polling, EnsureKindleFormatJob) check
  # this and do not enqueue again; only an explicit user action retries.
  # Rows from before source_sha256 existed (nil) match on the source row. A
  # failure older than a completed identical conversion no longer counts.
  def self.failed_before?(book_file, target_format, kind: "calibre")
    identical = where(book_file_id: book_file.id, target_format: target_format, kind: kind)
      .where("source_sha256 IS NULL OR source_sha256 = ?", book_file.sha256)
    failures = identical.where(status: "failed").where("error IS NULL OR error != ?", TIMEOUT_ERROR)
    last_success = identical.where(status: "completed").maximum(:created_at)
    failures = failures.where("created_at > ?", last_success) if last_success
    failures.exists?
  end

  # True when an identical conversion was refused for good by Calibre (the
  # source is DRM-protected, or Calibre has no input plugin for its format):
  # not even an explicit "Convert"/"Send" click can change that outcome.
  def self.refused_for_good?(book_file, target_format, kind: "calibre")
    where(book_file_id: book_file.id, target_format: target_format, kind: kind, status: "failed")
      .where("source_sha256 IS NULL OR source_sha256 = ?", book_file.sha256)
      .where("error = ? OR error LIKE ?", DRM_REFUSAL, "#{sanitize_sql_like(UNSUPPORTED_INPUT_ERROR)}%")
      .exists?
  end

  # Marks running conversions whose worker appears to have died as failed,
  # dropping them out of `active` scope so EnsureKindleFormatJob (and
  # ConversionsController) can retry them. A nil started_at — set only by
  # mark_running! — means the row is stuck too (crashed before it could even
  # stamp one). Returns the number of conversions swept.
  def self.sweep_stuck!(older_than: STUCK_AFTER)
    cutoff = Time.current - older_than
    swept = 0
    where(status: "running").where("started_at IS NULL OR started_at < ?", cutoff).find_each do |conversion|
      conversion.mark_failed!(TIMEOUT_ERROR)
      swept += 1
    end
    swept
  end

  # Pending again after a failure or a worker that died, so that its job,
  # which passes over every conversion that is not pending, does the work when
  # it runs once more. Stays as it is once completed, or while another
  # conversion of the book to the same format is active (the database allows
  # only one).
  def requeue!
    return if completed? || pending?

    update!(status: "pending", started_at: nil, finished_at: nil, error: nil)
  rescue ActiveRecord::RecordNotUnique
    nil
  end

  def mark_running!
    update!(status: "running", started_at: Time.current, error: nil)
  end

  def mark_completed!
    update!(status: "completed", finished_at: Time.current)
  end

  def mark_failed!(message)
    update!(status: "failed", finished_at: Time.current, error: message.to_s.byteslice(0, 4000))
  end

  private

  def stamp_source_sha256
    self.source_sha256 ||= book_file&.sha256
  end

  def target_differs_from_source
    return unless book_file
    return if ocr? # an OCR run is pdf -> pdf, a companion, not a new format
    errors.add(:target_format, "matches the source format") if target_format == book_file.format
  end
end
