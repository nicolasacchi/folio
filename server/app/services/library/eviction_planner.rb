# Suggests which on-device books to remove when a Kindle runs low on
# space. The goal: keep `low_space_threshold_mb` free *after* the pending
# queue lands, sacrificing books the reader is done with first.
#
# Candidate order:
#   1. finished    — progress > Book::READING_FINISHED_THRESHOLD (biggest first)
#   2. never opened — delivered ≥ NEVER_OPENED_AFTER ago, no reading state
#   3. dormant     — last opened ≥ DORMANT_AFTER ago (stalest first)
#
# Anything read recently or delivered recently is never suggested.
#
# Several readers may each have a state for one book on the device. The book
# is finished only when every one of them is, it was last opened when the
# latest of them was, and "never opened" means nobody has a state at all: a
# book one reader is done with is not taken from another who is midway.
module Library
  class EvictionPlanner
    NEVER_OPENED_AFTER = 7.days
    DORMANT_AFTER = 45.days

    Suggestion = Struct.new(:delivery, :book, :size, :reason, keyword_init: true)

    def initialize(device)
      @device = device
    end

    # Bytes that must be freed to honor the threshold once pending
    # downloads land and the evictions already asked for have happened.
    # Zero (or storage unknown) → empty plan.
    def needed_bytes
      return 0 unless @device.storage_known?
      shortfall = @device.low_space_threshold_bytes + @device.pending_bytes -
        @device.free_bytes - requested_bytes
      [ shortfall, 0 ].max
    end

    # What the evictions already requested (not yet acked) will free. Without
    # this every status report would pick the next batch while the daemon is
    # still working through — or, with REMOVALS off, never starting — the
    # last one.
    def requested_bytes
      @device.deliveries.evict_requested.includes(book: :book_files).sum { |d| (d.book.kindle_file || d.book.protected_kindle_file)&.size.to_i }
    end

    def plan
      needed = needed_bytes
      return [] if needed.zero?

      picked = []
      freed = 0
      candidates.each do |suggestion|
        break if freed >= needed
        picked << suggestion
        freed += suggestion.size
      end
      picked
    end

    # All evictable books in priority order (the device page shows this
    # even when space is fine, as "what would go first").
    def candidates
      states = @device.reading_states.group_by(&:book_id)

      scored = @device.deliveries.on_device.includes(book: :book_files).filter_map do |delivery|
        book = delivery.book
        size = (book.kindle_file || book.protected_kindle_file)&.size.to_i
        next if size.zero?

        rank = rank_for(delivery, states.fetch(book.id, []))
        next unless rank

        [ rank, Suggestion.new(delivery: delivery, book: book, size: size, reason: rank[:reason]) ]
      end

      scored.sort_by { |rank, suggestion| [ rank[:priority], rank[:order] ] }.map(&:last)
    end

    private

    # +states+: every reader's state of the delivery's book on this device.
    def rank_for(delivery, states)
      last_read = states.map(&:content_mtime).max
      if states.any? && states.all? { |state| state.progress_percent.to_f > Book::READING_FINISHED_THRESHOLD }
        { priority: 0, order: -state_size(delivery), reason: "finished" }
      elsif states.empty? && delivery.delivered_at <= NEVER_OPENED_AFTER.ago
        { priority: 1, order: -state_size(delivery), reason: "never opened" }
      elsif last_read && last_read <= DORMANT_AFTER.ago
        { priority: 2, order: last_read.to_i, reason: "dormant #{(Time.current - last_read).seconds.in_days.round} days" }
      end
    end

    def state_size(delivery)
      delivery.book.kindle_file&.size.to_i
    end
  end
end
