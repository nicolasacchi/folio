# The Kindle catalog: what the device-token API says about the library, and
# the four things a Kindle may ask (send a book to itself, ask for a removal
# from itself, cancel that, make a book on it the reader's own). The device is
# always `current_device`; no device id is read from a request, and a POST
# body is ignored.
#
# Any request may name the reader who is using the Kindle with `u=<reader id>`
# in the query string (see ReaderProfiles). Absent, malformed or unknown, the
# call is made for nobody and the answer is the one from before profiles.
#
# For a child, a book outside their catalog (ChildCatalog) does not exist: every
# route answers 404 not_found, the same as for an unknown id.
#
# Answers are JSON with `ok`. Failures are `{ ok: false, error: <code> }`; the
# two shapes the API has always had (401 unauthorized, 503 database busy) are
# unchanged. Checks run in order: Rack::Attack, the token (401), the device's
# catalog switch (404 catalog_off), then the route.
class Api::V1::Catalog::BaseController < Api::V1::BaseController
  VERSION = 1

  before_action :require_catalog!

  private

  # A switched-off surface is a 404 with a code, like a server that does not
  # have the API at all, so kindled can tell the two apart by the code.
  def require_catalog!
    return if current_device.catalog_available?

    render_error "catalog_off", :not_found
  end

  def render_error(code, status, **extra)
    render json: { ok: false, error: code }.merge(extra), status: status
  end

  def render_ok(**fields)
    render json: { ok: true, v: VERSION }.merge(fields)
  end

  # The answer of a mutation: what happened, and the state the book is in now.
  def render_result(result, book)
    render_ok result: result, state: KindleCatalog::BookStatus.for(book, current_device).state
  end

  def find_book
    book = current_audience.find(params[:public_id].to_s)
    render_error("not_found", :not_found) unless book
    book
  end

  def current_audience
    @current_audience ||= KindleCatalog::Audience.new(current_reader)
  end

  # The reader the call is made for, or nil. Read from the query string only,
  # like everything else here: a POST body is ignored.
  def current_reader
    return @current_reader if defined?(@current_reader)

    @current_reader = ReaderProfiles.find(current_device, request.query_parameters["u"])
  end
end
