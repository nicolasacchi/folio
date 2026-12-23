# Carries a user's web-reader ReaderPosition back onto their own .sdr
# bundle from a physical Kindle. Enqueued by ReaderController#update_position
# once it's decided write-back applies (see writeback_decision there); all
# the actual bundle rewriting lives in Reader::KindleWriteback.
#
# The position is anchored via Reader::Anchor: the saved `exact` snippet
# (plus its before/after context) is searched for in the book's own text
# stream to recover a raw byte offset Library::Krds can write as lpr/fpr.
class KindleWritebackJob < ApplicationJob
  queue_as :default

  # book/user rows can vanish between enqueue and perform (book deleted,
  # user removed) — nothing left to write back, just drop the job.
  discard_on ActiveRecord::RecordNotFound

  # Same source-format preference as ReaderController::ANCHOR_FORMATS —
  # only formats Reader::Anchor (via Library::Mobi.raw_text) can index.
  ANCHOR_FORMATS = %w[azw3 azw mobi prc].freeze

  def perform(book_id, user_id)
    book = Book.find(book_id)
    user = User.find(user_id)

    # variant: "" only (not whichever the user happens to be reading) —
    # Reader::Anchor anchors into the book's own MOBI/AZW3 text stream
    # (ANCHOR_FORMATS below), which has nothing to do with the separate
    # text-companion .txt (see Library::TextCompanion): there's no
    # anchoring support for that stream today, so a "text" position never
    # gets written back to the physical Kindle. Picking "" explicitly
    # (rather than an unordered find_by(book:, user:) over what's now a
    # multi-row-per-book-per-user table) keeps that limitation from
    # silently depending on row insertion order instead.
    position = ReaderPosition.find_by(book: book, user: user, variant: "")
    return if position.nil? || position.context.blank?

    exact = position.context["exact"]
    return if exact.blank?

    source = ANCHOR_FORMATS.filter_map { |format| book.usable_file_for(format) }.first
    return log("no anchorable source file for book #{book.id}") unless source

    offset = locate(source, exact, position.context)
    return log("could not locate anchor for book #{book.id}") if offset.nil?
    return if unchanged?(book, offset, user)

    result = write_back(book, offset, user: user)
    log("book #{book.id} written=#{result.written} reason=#{result.reason || "ok"}")
  end

  private

  def locate(source, exact, context)
    Reader::Anchor.locate(source, exact, before: context["before"], after: context["after"])
  rescue Library::Mobi::Unsupported
    nil
  rescue StandardError => e
    # Belt-and-braces alongside Library::Mobi::Unsupported: a corrupt or
    # adversarial source file reaching this deep into the MOBI/PalmDOC/KRDS
    # parsers should degrade to "could not anchor" like every other
    # unparseable-book case here, not fail the background job outright —
    # mirrors ReaderController#kindle_snippet's rescue StandardError for the
    # same source-reading path on the request side.
    Rails.logger.warn("[reader-writeback] anchor failed for #{source.absolute_path}: #{e.class}: #{e.message}")
    nil
  end

  # Nothing to do if the write-back this one would replace (the user's own,
  # or the shared one when they continue nobody's bookmark) already sits at
  # that position — avoids rewriting the bundle (and bumping content_mtime)
  # for a position update that resolved to the same raw offset.
  def unchanged?(book, offset, user)
    basis = Reader::KindleWriteback.latest_physical_state(book, user: user)
    return false unless basis

    Reader::KindleWriteback.web_state(book, user: basis.user)&.last_position == offset
  end

  # basis_state pins the write to the physical state we're actually
  # rewriting from; if another sync landed a newer one while we were
  # locating the anchor, Reader::KindleWriteback reports :stale — refetch
  # and retry once against the now-current bundle rather than clobbering it.
  def write_back(book, offset, user: nil)
    basis = Reader::KindleWriteback.latest_physical_state(book, user: user)
    result = Reader::KindleWriteback.call(book: book, offset: offset, basis_state: basis, user: user)
    return result unless result.reason == :stale

    basis = Reader::KindleWriteback.latest_physical_state(book, user: user)
    Reader::KindleWriteback.call(book: book, offset: offset, basis_state: basis, user: user)
  end

  def log(message)
    Rails.logger.info("[reader-writeback] #{message}")
  end
end
