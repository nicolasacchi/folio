# Removal from the calling Kindle, which the daemon carries out at its next
# sync (and only with REMOVALS=1 on the device):
#
#   POST /api/v1/catalog/books/:public_id/eviction         ask for it
#   POST /api/v1/catalog/books/:public_id/eviction/cancel  take the request back
#
# Both act on this device's own delivery of the book and are idempotent. A
# removal never deletes anything from the catalog.
class Api::V1::Catalog::EvictionsController < Api::V1::Catalog::BaseController
  REASON = "requested from Kindle".freeze

  def create
    book = find_book or return
    delivery = current_device.deliveries.delivered.find_by(book_id: book.id)
    return render_error("not_on_device", :conflict) unless delivery

    unless delivery.evict_requested?
      # The daemon last said removals are off: it would never act on this.
      return render_error("removals_off", :conflict) if current_device.keeps_books?

      delivery.request_eviction!(REASON)
      return render_result("requested", book)
    end
    render_result("already", book)
  end

  def cancel
    book = find_book or return
    delivery = current_device.deliveries.active.find_by(book_id: book.id)
    return render_error("not_on_device", :conflict) unless delivery

    if delivery.evict_requested?
      delivery.cancel_eviction!
      render_result("cancelled", book)
    else
      render_result("already", book)
    end
  end
end
