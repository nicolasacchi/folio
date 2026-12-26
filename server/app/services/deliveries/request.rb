# Queues a book for a device ("Send to Kindle"): the one body behind the web
# button (DeliveriesController#create) and the Kindle's own catalog
# (Api::V1::Catalog::DeliveriesController). It creates the Delivery or re-arms
# a removed (or removal-requested) one, applies a requested variant, and queues
# the job that builds or converts the Kindle copy. It never decides how the
# answer is worded: callers read the Result.
#
# The book on that device belongs to whoever sent it: a delivery created here,
# or started again after it was removed, gets `reader` as its owner (nobody
# when the caller knows no reader), and with it the reading that Kindle holds
# of the book for nobody (Delivery#claim_unowned_reading!): a shared book that
# was removed and is sent again opens at its old bookmark. A delivery that is
# still active, a pending removal taken back included, keeps the owner it has.
#
# How long the book stays there is for the latest send to say: only a program
# gives a number of days (Library::Import), so a book somebody sends by hand
# stays, whoever sent it before.
#
# Refusals that apply to every caller (an external entry, a DRM-protected book)
# come back as an outcome instead of an exception.
module Deliveries
  class Request
    # outcome: :queued (a new row), :rearmed (a removed or removal-requested row
    # started again), :already (an active row existed), :external, :drm_blocked.
    # variant_switched: an already-queued copy changed variant (not a new send).
    Result = Struct.new(:outcome, :delivery, :variant_switched, keyword_init: true) do
      def refused? = outcome.in?(%i[external drm_blocked])
      def fresh? = outcome == :queued
      # A new or re-armed send, as opposed to one that was already in place.
      def queued? = outcome.in?(%i[queued rearmed])
    end

    # variant: one of Delivery::VARIANTS to set, or nil to leave an existing
    # delivery's own choice alone (the Kindle never sets one). via: "web" or
    # "kindle", recorded on a new or re-armed delivery. reader: the User who
    # is sending, or nil. keep_days: see Delivery, or nil for a book that stays.
    def self.call(book:, device:, variant: nil, via: "web", reader: nil, keep_days: nil)
      new(book: book, device: device, variant: variant, via: via, reader: reader, keep_days: keep_days).call
    end

    def initialize(book:, device:, variant:, via:, reader:, keep_days:)
      @book = book
      @device = device
      @variant = variant
      @via = via
      @reader = reader
      @keep_days = keep_days
    end

    def call
      return Result.new(outcome: :external) if @book.external_entry?
      return Result.new(outcome: :drm_blocked) if @book.kindle_blocked_by_drm?

      # One transaction from the reading of the row to its last change: a report
      # of the Kindle that asks for the book's removal comes before or after all
      # of it.
      result = Delivery.transaction { send_out }
      queue_files(result.delivery)
      result
    end

    private

    def send_out
      delivery = Delivery.find_or_create_by!(book: @book, device: @device) do |new_row|
        new_row.requested_via = @via
        new_row.owner = @reader
        new_row.keep_days = @keep_days
      end
      # Captured now, before any further save on `delivery` below — AR's
      # own previously_new_record? tracks only the *most recent* save, so
      # the update!/reactivate! calls further down would otherwise reset it
      # to false even for a delivery that was, in fact, just created here.
      fresh = delivery.previously_new_record?
      delivery.claim_unowned_reading! if fresh
      # Re-sending a book that was previously removed (or queued for
      # removal) re-arms the existing row. Computed before the variant-
      # handling block below (and before `reactivate!` clears these
      # columns), since `variant_switched` needs to know whether this is
      # really a fresh queue rather than a change to something already in
      # flight.
      requeued = delivery.removed? || delivery.evict_requested?
      delivery.keep_for!(@keep_days)
      variant_switched = switch_variant(delivery, fresh: fresh, requeued: requeued)
      rearm(delivery) if requeued

      outcome = fresh ? :queued : (requeued ? :rearmed : :already)
      Result.new(outcome: outcome, delivery: delivery, variant_switched: variant_switched)
    end

    # Only a book that left the Kindle changes hands: one whose removal is
    # merely taken back keeps its owner, and nothing of its reading moves.
    def rearm(delivery)
      returning = delivery.removed?
      delivery.requested_via = @via
      delivery.owner = @reader if returning
      delivery.reactivate!
      delivery.claim_unowned_reading! if returning
    end

    # The variant has to be genuinely absent (not just falsy/unrecognized)
    # to leave an existing delivery's own choice alone, or a plain re-send
    # click (no variant param at all) would quietly reset it back to "auto".
    # A fresh delivery already defaults to "auto" via the column default.
    def switch_variant(delivery, fresh:, requeued:)
      return false unless @variant && delivery.variant != @variant

      delivery.update!(variant: @variant)
      # Only a "switch" of an already-queued/delivered copy — a variant
      # choice made on the same request that created (or re-arms) the row
      # is just how that send was queued, not a change to something
      # already in flight.
      !fresh && !requeued
    end

    def queue_files(delivery)
      # variant "text" needs its own build: the AZW3 companion isn't a real
      # book_files row a normal conversion produces (see
      # Book#queue_text_companion!) — a no-op once it's already usable or a
      # build is already queued. engine: the source file's own text_engine
      # (mirrors OcrBookJob's refresh) so an on-demand rebuild here — e.g. a
      # "switch to text only" click landing right after a "deep" companion's
      # AZW3 half failed and left it unusable — preserves whichever engine
      # the book was actually built with instead of silently reverting a
      # "deep" re-OCR back to the "layer" default.
      if delivery.variant == "text"
        @book.queue_text_companion!(engine: @book.text_companion_source_file&.text_engine || "layer")
      end
      # A queued book with no Kindle-readable file gets one converted now;
      # one with a file gets its delivery copy built (cover + PDOC identity).
      if @book.kindle_file
        PrepareKindleFileJob.perform_later(@book.id)
      else
        EnsureKindleFormatJob.perform_later(@book.id, force: true)
      end
    end
  end
end
