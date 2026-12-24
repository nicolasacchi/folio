# Whose reading a device call is about: the optional header
# `X-Reader-Id: <user id>`, which a Kindle sends for a book whose sidecar it
# holds for a named reader; without the header the reader is the book's owner
# on the calling device (Delivery#owner), nobody for a shared book. The header
# is taken at its word whether or not the device's "Reader profiles" switch is
# on: the switch decides what the Kindle shows, not whose data this is. A
# header that names no user is an error (422, "unknown reader") and never
# falls back to the owner.
module NamesReader
  private

  def reader_id = request.headers["X-Reader-Id"]

  # The user X-Reader-Id names; nil when it names nobody that exists.
  def named_reader
    return @named_reader if defined?(@named_reader)

    @named_reader = reader_id.match?(ReaderProfiles::ID) ? User.find_by(id: reader_id.to_i) : nil
  end

  def reader_known? = reader_id.nil? || named_reader.present?

  def reader_for(delivery) = reader_id.nil? ? delivery.owner : named_reader

  def render_unknown_reader
    render json: { error: "unknown reader" }, status: :unprocessable_content
  end
end
