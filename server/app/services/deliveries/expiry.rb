# Asks a Kindle to remove the books whose days there are over
# (Delivery#keep_days). They stay in the library.
#
# Two things keep a book on the Kindle. A highlight or a note, whoever made it
# and wherever, keeps it for good. A reader in the middle of it keeps it for now:
# the question comes again with the next status report.
#
# Days can pass between the request and the Kindle's next sync, so both count
# until the book is gone (.reconsider).
module Deliveries
  module Expiry
    REASON = "expired".freeze
    # A reader who has not opened an unfinished book for this long has left it.
    LEFT_AFTER = 14.days

    module_function

    # Takes back the removals asked for here that are not wanted any more, and
    # returns their deliveries.
    def reconsider(deliveries)
      deliveries.evict_requested.where(evict_reason: REASON).select do |delivery|
        if delivery.noted?
          delivery.cancel_eviction!
        elsif !delivery.device.lets_books_expire? || being_read?(delivery.book_id)
          delivery.withdraw_eviction!
        end
      end
    end

    def call(device)
      return unless device.lets_books_expire?

      device.deliveries.on_device.where.not(keep_days: nil).find_each do |delivery|
        next unless delivery.days_over?

        if delivery.noted?
          delivery.keep_for!(nil)
        elsif !being_read?(delivery.book_id)
          delivery.request_eviction!(REASON)
        end
      end
    end

    # Of each reader only the latest place counts: who finished the book on the
    # Kindle is not still in the middle of it on the website.
    def being_read?(book_id)
      places = ReadingState.where(book_id: book_id).pluck(:user_id, :content_mtime, :progress_percent) +
               ReaderPosition.where(book_id: book_id).pluck(:user_id, :updated_at, :percent)
      places.group_by(&:first).values.any? do |own|
        _reader, at, percent = own.max_by(&:second)
        at > LEFT_AFTER.ago && (percent.nil? || percent <= Book::READING_FINISHED_THRESHOLD)
      end
    end
  end
end
