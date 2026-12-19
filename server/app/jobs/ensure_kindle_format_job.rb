# Guarantees every book has a file the stock Kindle reader can open by
# auto-converting the best source when none exists yet. Target is a joint
# MOBI6+KF8 file: the reader opens the KF8 half, while the firmware's
# Library UI only shows cover art for MOBI6 containers (KF8-only AZW3
# renders as a cover-less text tile — verified on 5.19.2).
class EnsureKindleFormatJob < ApplicationJob
  queue_as :default

  TARGET_FORMAT = "mobi".freeze
  # Conversion::SOURCE_PREFERENCE, minus the formats the stock Kindle reader
  # already opens directly — picking one of those as a "source" here would
  # be moot anyway, since #perform already bails out via book.kindle_file
  # whenever a Kindle-native file exists. Same richest-first ordering, one
  # source of truth.
  CONVERSION_SOURCE_PREFERENCE = (Conversion::SOURCE_PREFERENCE - Book::KINDLE_FORMATS).freeze

  # force: true is for an explicit user action ("Send to Kindle", "Convert
  # all"): it retries an identical conversion that failed before, which the
  # automatic entry points never do.
  def perform(book_id, force: false)
    book = Book.find_by(id: book_id)
    return unless book
    return if book.kindle_file
    return if book.external_entry? # no file at all, by design
    return if book.conversions.active.where(target_format: %w[mobi azw3]).exists?

    # The target is MOBI, or AZW3 when a (protected) MOBI already holds that
    # slot: a result of the same format as an existing file can't be stored.
    # Protected files and KFX (no Calibre input) are never sources; a book
    # left with none of them simply has nothing to convert.
    target = book.kindle_conversion_target
    return unless target

    source = book.conversion_source_for(target, preference: CONVERSION_SOURCE_PREFERENCE)
    return unless source
    # Calibre's own refusal (DRM, no input plugin) is final: not even a
    # forced run can change it.
    return if Conversion.refused_for_good?(source, target)
    # An identical conversion that already failed is only retried by an
    # explicit user action (force), never from an automatic entry point.
    return if !force && Conversion.failed_before?(source, target)

    conversion = book.conversions.create!(book_file: source, target_format: target)
    ConvertBookJob.perform_later(conversion.id)
  rescue ActiveRecord::RecordNotUnique
    # The active-scope check above is a cheap fast path, but it's still
    # check-then-act — the partial unique index on (book_id, target_format)
    # (see the add_unique_index_on_active_conversions migration) is the real
    # guard. Losing this race means another worker just inserted the active
    # conversion for this book/target; its own perform already enqueued the
    # ConvertBookJob, so there's nothing left to do here.
    nil
  end
end
