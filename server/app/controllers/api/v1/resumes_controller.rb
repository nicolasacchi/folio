# GET /api/v1/books/:public_id/resume — where a reader left a book on the
# website, asked by the Kindle at the moment they open it there. The same
# object as the manifest's items[].resume member for that reader, or null:
# nothing saved, no place in the Kindle's file, or a file this device is not
# told to hold. See NamesReader for whose place it is.
class Api::V1::ResumesController < Api::V1::BaseController
  include NamesReader

  def show
    delivery = find_delivery! or return
    return render_unknown_reader unless reader_known?

    render json: { ok: true, v: 1, resume: offer(delivery, reader_for(delivery)) }
  end

  private

  # A page saved seconds ago is worked out here and now: who puts the phone
  # down and picks up the Kindle must not get the page before. The daemon
  # waits two seconds; an answer that takes longer is stored all the same.
  def offer(delivery, reader)
    file = delivery.book.kindle_file
    place = Reader::WebPlace.places.find_by(book_id: delivery.book_id, user_id: reader.id) if reader && file
    return nil unless place

    place = Reader::WebPlace.locate!(place) if Reader::WebPlace.stale?(place, file.delivery_sha256)
    Reader::WebPlace.offer(place, sha256: file.delivery_sha256(variant: delivery.variant))
  end
end
