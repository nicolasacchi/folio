# Runs one queued Conversion through ebook-convert and ingests the result
# as an additional file of the same book, or puts it in the place of the
# copy an earlier conversion made (its source has changed since). A source that
# changes while the conversion is reading it is converted once more at the end.
class ConvertBookJob < ApplicationJob
  queue_as :conversion

  # ebook-convert can exit 0 while writing a near-empty (or missing) file —
  # e.g. it can't read an ocrmypdf text layer, so "converting" an OCR'd scan
  # silently produces 0 bytes. Book 39589's Convert-to-TXT (Conversion #7941)
  # did exactly this: the 0-byte txt still got ingested and, because both
  # Book::READABLE_FORMATS and KINDLE_FORMATS rank txt above pdf, became the
  # book's readable_file AND kindle_file — blank reader, broken book page. No
  # legitimately converted book of any target format is ever this small, so
  # anything below the floor is treated as a silent tool failure rather than
  # ingested.
  MIN_OUTPUT_SIZE = 128

  def perform(conversion_id)
    conversion = Conversion.find_by(id: conversion_id)
    return unless conversion&.pending?

    # A protected file is never converted, OCR'd or processed: record the
    # outcome and stop. Not an error, so nothing is retried.
    if conversion.book_file.drm_protected?
      conversion.mark_failed!(Conversion::DRM_REFUSAL)
      return
    end

    begin
      convert(conversion)
    ensure
      Library::Reconversion.catch_up(conversion)
    end
  end

  private

  def convert(conversion)
    source = conversion.book_file
    book = conversion.book
    # What is about to be read, which may be newer than what was queued.
    conversion.source_sha256 = source.sha256
    conversion.mark_running!

    had_fulltext = BookSearch.stored_fulltext(book.id).present?
    new_text = false

    Dir.mktmpdir("conversion") do |dir|
      target = File.join(dir, "#{Library.filename_stem(book)}.#{conversion.target_format}")
      # MOBI targets get the joint MOBI6+KF8 container: KF8 rendering for
      # the reader, MOBI6 outside so the Library UI shows the cover.
      options = conversion.target_format == "mobi" ? Library::KindlePrep::COMBO_OPTIONS : []
      # #read_source_path is the OCR companion (see Library::Ocr,
      # OcrBookJob) when one is fresh, else the raw file — only ever
      # differs for a pdf source, so converting an OCR'd pdf carries its
      # text layer into the derived epub/txt/etc. instead of starting from
      # the original scan's bare images.
      Calibre.convert(source.read_source_path, target, options: options)

      output_size = File.exist?(target) ? File.size(target) : 0
      if output_size < MIN_OUTPUT_SIZE
        conversion.mark_failed!(
          "ebook-convert produced only #{output_size} bytes — treating as a failed conversion instead of ingesting it"
        )
        return
      end

      earlier = book.file_for(conversion.target_format)
      if earlier&.source == "converted"
        Reader::KindleText.keep(earlier, path: earlier.absolute_path, sha256: earlier.sha256,
                                         counted_in: book.kindle_file&.delivery_sha256)
        earlier.replace_content!(target)
        new_text = conversion.target_format == IndexBookJob::TEXT_SOURCE_PREFERENCE.first
      else
        Library::Ingest.call(
          target,
          original_filename: File.basename(target),
          book: book,
          source: "converted",
          enqueue_followups: false
        )
      end
    end

    conversion.mark_completed!
    # A queued-for-device book needs its delivery copy rebuilt from the
    # fresh file (cover + personal-document identity).
    PrepareKindleFileJob.perform_later(book.id) if book.deliveries.active.exists?
    # had_fulltext (captured above, before the conversion ran) is what
    # tells "still missing" apart from "already indexed" — only queue
    # extraction for a book that's actually opted in and doesn't have it
    # yet, or every conversion of every opted-out book (the common case,
    # since fulltext defaults off) would fire a pointless FTS write. Left
    # on IndexBookJob's own :indexing queue rather than forced onto
    # :conversion: pinning another job's queue here is the anti-pattern
    # that once stranded 8,498 jobs for eight days when that worker failed
    # to register (see CatalogOperationJob#index_fulltext) — and a
    # minutes-long extraction on this queue would block reader
    # auto-conversions and Kindle prep behind it.
    # new_text: the copy that was just replaced is the one the stored text is
    # taken from before any other, so that text is of the old content.
    IndexBookJob.perform_later(book.id) if book.fulltext_enabled? && (!had_fulltext || new_text)
  rescue Calibre::DrmProtected
    # Calibre's own verdict on a file Folio's header check did not flag:
    # same outcome as a detected one, so the shelf shows no failure badge.
    conversion.book_file.mark_drm_from_calibre!
    conversion.mark_failed!(Conversion::DRM_REFUSAL)
  rescue Calibre::UnsupportedInput => error
    # Permanent for this format on this Calibre build (e.g. no KFX input).
    conversion.mark_failed!("#{Conversion::UNSUPPORTED_INPUT_ERROR}#{conversion.book_file.format.upcase} files (no input plugin). #{error.message}")
  rescue Calibre::Error, Library::Ingest::UnsupportedFormat => error
    conversion.mark_failed!(error.message)
  rescue StandardError => error
    # Unlike the two expected errors above, this file wasn't necessarily
    # unconvertible — leaving the conversion "running" would block every
    # future auto-retry (ensure_epub_conversion / ConversionsController
    # both skip while an active conversion exists). Mark it failed but
    # re-raise so ActiveJob/SolidQueue still records and can retry the job.
    conversion.mark_failed!(error.message)
    raise
  end
end
