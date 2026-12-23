# POST /api/v1/catalog/books/:public_id/reader?u=<reader id> — "Make it mine".
#
# The calling Kindle's active delivery of the book becomes reader `u`'s
# (Delivery#give_to!, which also makes the reading this Kindle recorded for
# nobody theirs). It needs a reader (422 no_reader) and a book that is on its
# way to or on this device (409 not_on_device). Idempotent.
class Api::V1::Catalog::ReadersController < Api::V1::Catalog::BaseController
  def create
    book = find_book or return
    return render_error("no_reader", 422) unless current_reader

    delivery = current_device.deliveries.active.find_by(book_id: book.id)
    return render_error("not_on_device", :conflict) unless delivery

    render_result(delivery.give_to!(current_reader) ? "claimed" : "already", book)
  end
end
