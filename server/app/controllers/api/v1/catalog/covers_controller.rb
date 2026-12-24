# GET /api/v1/catalog/books/:public_id/cover — the small grayscale cover of any
# catalog book (the one the screen's `cover` hash describes). A cover is
# metadata, so a DRM-protected book's is served too; its file never is. With `u`
# naming a child, only the covers of their books are.
class Api::V1::Catalog::CoversController < Api::V1::Catalog::BaseController
  def show
    book = find_book or return
    cover = Library::HomeCovers.ensure(book)
    return render_error("not_found", :not_found) unless cover

    send_file cover, type: "image/jpeg", disposition: "inline"
  end
end
