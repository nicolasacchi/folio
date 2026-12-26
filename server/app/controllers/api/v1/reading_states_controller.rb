# Reading-progress sync: the daemon uploads a tar.gz of a book's `.sdr`
# sidecar directory and downloads the newest bundle across devices
# (latest-modified-wins, as designed in the research notes).
#
# A reading state is one reader's (see ReadingState); NamesReader says whose
# a request is about. A header that names no user is an error, so one
# reader's sidecar cannot land on another's row.
class Api::V1::ReadingStatesController < Api::V1::BaseController
  include NamesReader

  MAX_BUNDLE_BYTES = 20.megabytes
  # The SHA-256 of the book file the bundle's offsets count in, both ways. A
  # daemon that does not send it says nothing about it.
  BOOK_SHA256_HEADER = "X-Book-Sha256".freeze

  # The newest bundle of the reader across devices; never another reader's.
  def show
    delivery = find_delivery! or return
    return render_unknown_reader unless reader_known?

    book = delivery.book
    state = book.latest_reading_state(user: reader_for(delivery), for_device: current_device)
    if state.nil? || !File.exist?(state.absolute_path)
      return render json: { error: "no reading state" }, status: :not_found
    end

    response.headers["X-Sdr-Mtime"] = state.content_mtime.to_i.to_s
    response.headers["X-Sdr-Sha256"] = state.sha256
    response.headers["X-Sdr-Device-Id"] = state.device_id.to_s
    response.headers[BOOK_SHA256_HEADER] = state.kindle_sha256 if state.kindle_sha256
    send_file state.absolute_path,
      filename: "#{book.public_id}.tar.gz",
      type: "application/gzip",
      disposition: "attachment"
  end

  def update
    # Evict-requested deliveries are accepted here (and only here): the
    # daemon uploads the last sidecar before it removes the book.
    delivery = find_delivery!(include_evicting: true) or return
    return render_unknown_reader unless reader_known?

    mtime = request.headers["X-Sdr-Mtime"].to_i
    return render json: { error: "X-Sdr-Mtime header required" }, status: :unprocessable_content if mtime <= 0

    # A Kindle with a fast clock must not win "latest mtime wins" for good:
    # nothing is newer than the server's own clock (plus the skew we
    # tolerate everywhere else).
    mtime = [ mtime, Time.current.to_i + Device::CLOCK_SKEW_WARNING_SECS ].min

    # Rewind in case a middleware (e.g. form parsing) already read the body.
    request.body.rewind if request.body.respond_to?(:rewind)
    body = request.body.read(MAX_BUNDLE_BYTES + 1) || "".b
    return render json: { error: "empty body" }, status: :unprocessable_content if body.empty?
    return render json: { error: "bundle too large" }, status: :content_too_large if body.bytesize > MAX_BUNDLE_BYTES

    state = ReadingState.for_upload(
      book: delivery.book, device: current_device, user: reader_for(delivery), shared: delivery.user_id.nil?
    )
    state.store!(body, content_mtime: Time.zone.at(mtime), kindle_sha256: book_sha256)
    ParseSidecarJob.perform_later(state.id)
    # ok means that the highlights and notes are in Folio: the Kindle may take one
    # out of its file next, and its next upload writes over this bundle, both
    # before the job has read it. A bundle nobody can read is kept all the same.
    Library::SidecarAnnotations.import_bundle(state)

    # A Kindle sends this right before it deletes a book whose days are over. When
    # it tells of a note or a reader, the book stays: everything is stored, and the
    # refusal is what keeps the daemon from deleting. It must not be a 5xx: the
    # daemon tries that again at once, is told ok, and deletes.
    if Deliveries::Expiry.reconsider(delivery.book.deliveries).include?(delivery)
      return render json: { error: "the book stays on this Kindle" }, status: :conflict
    end

    render json: { ok: true, mtime: state.content_mtime.to_i, sha256: state.sha256 }
  end

  private

  # Not worth refusing a bookmark for: anything but a checksum is no answer.
  def book_sha256
    sha256 = request.headers[BOOK_SHA256_HEADER].to_s.downcase
    sha256 if Reader::KindleText::SHA256.match?(sha256)
  end
end
