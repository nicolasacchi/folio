# Small grayscale cover for the Folio Home page on the Kindle (kindled
# `HOME=1`). Same scoping as thumbnails: only a book queued to this device.
# `?size=large` serves the 480x720 rendition used for the hero cover; anything
# else is the 240x320 thumbnail.
class Api::V1::HomeCoversController < Api::V1::BaseController
  def show
    book = find_delivered_book! or return

    cover = Library::HomeCovers.ensure(book, large: params[:size] == "large")
    return render json: { error: "no cover" }, status: :not_found unless cover

    send_file cover, type: "image/jpeg", disposition: "inline"
  end
end
