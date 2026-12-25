# POST /api/v1/books/:public_id/places: a Kindle is about to replace its file of
# a book and asks where the offsets in its sidecar lie in the new one.
#
#   { "from": sha256 of the file they count in, "to": sha256 of the new file,
#     "offsets": [120034, …], "ranges": [[1200, 1260], …] }
#   → { "offsets": [{ "at": 120110, "how": "same" | "near" | "share" }, …],
#       "ranges": [[1290, 1350], null, …] }
#
# in the order of the question; how: see Reader::KindleText::Place. A range
# whose words are gone is null, and the Kindle takes it out of the sidecar. So a
# text that is not known, cannot be read or has no words is a 404, never a text
# without the passage: the Kindle then leaves its sidecar as it is.
class Api::V1::PlacesController < Api::V1::BaseController
  MAX_ASKED = 2000

  def create
    # The Kindle still holds what it is asked to remove.
    book = find_delivered_book!(include_evicting: true) or return

    offsets = params.fetch(:offsets, [])
    ranges = params.fetch(:ranges, [])
    return render_error("offsets and ranges are lists of offsets", :unprocessable_content) unless
      asked?(offsets) { |offset| offset?(offset) } &&
      asked?(ranges) { |range| range.is_a?(Array) && range.size == 2 && range.all? { |offset| offset?(offset) } }

    from, to = params.values_at(:from, :to).map { |sha256| text(book, sha256) }
    return render_error("unknown version", :not_found) unless from && to

    render json: {
      offsets: offsets.map { |offset| from.move_offset(offset, to: to).to_h },
      ranges: ranges.map { |first, last| from.move_range(first, last, to: to) }
    }
  end

  private

  def asked?(list, &)
    list.is_a?(Array) && list.size <= MAX_ASKED && list.all?(&)
  end

  def offset?(value) = value.is_a?(Integer) && value >= 0

  # A checksum has to be named: without one KindleText means the present file.
  def text(book, sha256)
    Reader::KindleText.find(book, sha256.downcase) if sha256.is_a?(String) && sha256.present?
  end

  def render_error(message, status)
    render json: { error: message }, status: status
  end
end
