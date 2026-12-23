# Where a reader left a book on the website, as a Kindle can open it: an
# offset into the text of the exact file that Kindle holds.
#
# The offset is worked out once per saved place (.locate!) and kept on the
# ReaderPosition row, together with the file it counts in and the save it
# was made from. A place saved since, or a file prepared again, makes it
# stale, and a stale one is never offered.
#
# Only the KF8 half counts, the one the Kindle's reader opens. A book whose
# Kindle file has none (a PDF, a KFX, a plain MOBI6) gets no offer.
module Reader
  module WebPlace
    # The text variant of a book paginates another file (see ReaderPosition).
    VARIANT = "".freeze
    # The website's fraction is the end of the page on the screen. A page of
    # text or so comes off, so that the book opens before the place rather
    # than after it.
    FRACTION_LEAD = 1500

    module_function

    # The saved places that can be offered at all.
    def places = ReaderPosition.where(variant: VARIANT)

    # Is the book on a Kindle that opens books at the website's place? Until
    # then nothing is worked out for it.
    def wanted?(book_id)
      Delivery.active.where(book_id: book_id, device_id: Device.resuming.select(:id)).exists?
    end

    # Has the place not been worked out for this save and this file?
    def stale?(position, sha256)
      position.kindle_located_for != position.updated_at || position.kindle_sha256 != sha256
    end

    # Works the offset out and stores it, a failure included, so that nobody
    # tries again before the place or the file changes. The time of the
    # reading (updated_at) stays as it is, and a place saved in the meantime
    # is left alone: it is stale until its own turn.
    def locate!(position)
      file = position.book.kindle_file
      return position unless file

      offset, length, exact = locate(position, file)
      position.class.where(id: position.id, updated_at: position.updated_at).update_all(
        kindle_position: offset, kindle_length: length, kindle_exact: exact,
        kindle_sha256: file.delivery_sha256, kindle_located_for: position.updated_at
      )
      position.reload
    end

    # What a Kindle told to hold the file +sha256+ is offered; nil when the
    # place is stale, could not be worked out or is another file's.
    def offer(position, sha256:)
      return nil if stale?(position, sha256) || position.kindle_position.nil? || position.percent.nil?

      {
        position: position.kindle_position, length: position.kindle_length,
        percent: position.percent.clamp(0, 100).round(1), at: position.updated_at.to_i,
        exact: position.kindle_exact, sha256: position.kindle_sha256
      }
    end

    # [offset, length of the text, was the page itself found], or nil.
    def locate(position, file)
      length = Library::Mobi.text_length(file.delivery_path, half: :kf8)
      return nil unless length&.positive?

      context = position.context || {}
      offset = Reader::Anchor.locate(file, context["exact"], before: context["before"], after: context["after"], half: :kf8)
      return [ offset, length, true ] if offset
      return nil unless position.fraction

      [ estimate(position.fraction, length), length, false ]
    rescue Library::Mobi::Unsupported, SystemCallError
      nil
    end

    # The offset for a page known only by how far into the book it ends.
    def estimate(fraction, length)
      ((fraction * length).round - FRACTION_LEAD).clamp(0, length - 1)
    end
  end
end
