class Api::V1::BookFilesController < Api::V1::BaseController
  CHUNK_BYTES = 64.kilobytes

  # Streams one byte slice of a file; Rack calls #each then #close.
  class RangeBody
    def initialize(path, first, last)
      @path = path
      @first = first
      @last = last
    end

    def each
      File.open(@path, "rb") do |io|
        io.seek(@first)
        remaining = @last - @first + 1
        while remaining.positive? && (chunk = io.read([ CHUNK_BYTES, remaining ].min))
          remaining -= chunk.bytesize
          yield chunk
        end
      end
    end

    def close; end
  end

  def show
    book = find_delivered_book! or return

    file = params[:fmt].present? ? book.file_for(params[:fmt]) : book.kindle_file
    # A protected file is never handed to a device, even by explicit format.
    file = nil if file&.drm_protected?
    delivery = current_device.deliveries.find_by(book: book)
    # This device's own variant choice (see Delivery#variant) — same
    # variant both the existence check and send_file resolve, so they can
    # never disagree.
    variant = delivery&.variant || "auto"
    path = file&.delivery_path(variant: variant)
    sha256 = file&.delivery_sha256(variant: variant)
    if file.nil? || !File.exist?(path)
      return render json: { error: "file not found" }, status: :not_found
    end

    # The daemon resumes an interrupted download with `Range: bytes=N-`.
    # Rails' send_file ignores Range, and a silent 200 would restart the
    # download from zero every time (an hour-long cap becomes a hard size
    # limit), so ranges are answered here.
    response.headers["Accept-Ranges"] = "bytes"
    size = File.size(path)
    ranges = Rack::Utils.byte_ranges(request.env, size)

    if ranges&.empty?
      response.headers["Content-Range"] = "bytes */#{size}"
      head :range_not_satisfiable
    elsif ranges&.size == 1
      # Delivered means the last byte was served: a 4 MiB chunk in the
      # middle of a book is not a delivery (and costs no write per chunk).
      stamp_delivered(delivery, sha256) if ranges.first.last == size - 1
      send_range(path, ranges.first, size, file.delivery_filename(variant: variant))
    else
      # No Range, a malformed one, or a multi-range request (not supported:
      # served in full, which RFC 9110 allows).
      stamp_delivered(delivery, sha256)
      send_file path, filename: download_filename(book, file, variant), type: "application/octet-stream",
        disposition: "attachment"
    end
  end

  private

  # A HEAD serves no bytes and is no delivery.
  def stamp_delivered(delivery, sha256)
    return if request.head?

    delivery&.update!(delivered_at: Time.current, delivered_sha256: sha256)
  end

  # The name the manifest advertises for this book on this device
  # (Device#delivery_filenames), so a collision-disambiguated name is also
  # what the download offers. An explicit other format keeps its own name.
  def download_filename(book, file, variant)
    advertised = current_device.delivery_filenames[book.id] if file == book.kindle_file
    advertised || file.delivery_filename(variant: variant)
  end

  def send_range(path, range, size, filename)
    response.headers["Content-Range"] = "bytes #{range.first}-#{range.last}/#{size}"
    response.headers["Content-Length"] = range.size.to_s
    response.headers["Content-Disposition"] =
      ActionDispatch::Http::ContentDisposition.format(disposition: "attachment", filename: filename)
    response.status = :partial_content
    response.content_type = "application/octet-stream"
    self.response_body = RangeBody.new(path, range.first, range.last)
  end
end
