# POST /api/v1/catalog/books/:public_id/delivery — "Send to this Kindle".
#
# It queues the book for the calling device only, through the same
# Deliveries::Request as the web button. A book that cannot be sent is refused
# (the web has two refusals, DRM and external; the Kindle also refuses a book
# with nothing to convert from, because it cannot show a conversion error
# later). Idempotent: answering twice queues once. A delivery this creates or
# re-arms belongs to the reader `u` names (to nobody without one); one that
# was already active keeps its owner.
class Api::V1::Catalog::DeliveriesController < Api::V1::Catalog::BaseController
  def create
    book = find_book or return
    status = KindleCatalog::BookStatus.for(book, current_device)
    return render_unsendable(status.reason) if status.unsendable?

    delivery = current_device.deliveries.active.find_by(book_id: book.id)
    # A book that is still on the Kindle with a removal pending: a send only
    # takes the removal back. reactivate! would clear delivered_at of a book
    # the Kindle still has.
    if delivery&.evict_requested?
      delivery.cancel_eviction!
      return render_result("already", book)
    end

    # Caps count only a send that would create or re-arm a row. The day's
    # place is reserved first (atomic), the queue is checked under a lock on
    # the device so sends in flight together cannot all pass the same count.
    reserved = delivery.nil?
    return render_error("send_cap", :too_many_requests) if reserved && !KindleCatalog::SendCaps.reserve!(current_device)

    result = nil
    full = false
    begin
      current_device.with_lock do
        if reserved && KindleCatalog::SendCaps.queue_full?(current_device)
          full = true
        else
          result = Deliveries::Request.call(book: book, device: current_device, variant: nil, via: "kindle",
                                            reader: current_reader)
        end
      end
    rescue StandardError
      KindleCatalog::SendCaps.release!(current_device) if reserved
      raise
    end

    if full || result.refused? || !result.queued?
      KindleCatalog::SendCaps.release!(current_device) if reserved
    end
    return render_error("queue_full", :too_many_requests) if full

    # "Try again" on a failed conversion queued another forced job: restart
    # the grace in which the page says converting, not failed.
    result.delivery.touch if result.outcome == :already && status.can_retry
    return render_unsendable(result.outcome == :external ? "external" : "drm") if result.refused?

    render_result(result.outcome.to_s, book)
  end

  private

  def render_unsendable(reason)
    render_error "unsendable", 422, reason: reason
  end
end
