# Small grayscale covers for the Folio Home page that kindled serves on the
# Kindle (see kindled/README.md, "Folio Home"). Distinct from
# Library::Thumbnails on purpose: that one is a firmware cache file named by
# the EXTH ASIN; this one is a content-addressed e-ink cover the daemon
# verifies by sha256 and stores under /mnt/us/privatecloud/home/covers.
module Library
  module HomeCovers
    WIDTH = 240
    HEIGHT = 320
    QUALITY = 75
    # The hero cover on Folio Home is a 240x360 CSS px box at device pixel
    # ratio 2, so its rendition is fit within 480x720 (never enlarged).
    LARGE_WIDTH = 480
    LARGE_HEIGHT = 720
    LARGE_QUALITY = 80
    # Qualities tried in turn for the large rendition when it is over MAX_BYTES.
    LARGE_FALLBACK_QUALITY = 60
    # A cover whose thumbnail has a mean luminance (0..1) at or above this is a
    # blank white page, not a cover: the book is announced without one and the
    # Home page typesets a cover instead.
    BLANK_LUMINANCE = 0.97
    # The daemon refuses anything larger (kindled MAX_HOME_COVER_BYTES); a
    # bigger result is treated as "no cover" rather than offered and rejected.
    MAX_BYTES = 262_144

    module_function

    def root
      Library.base_root.join("home_covers")
    end

    def path(book)
      root.join("#{book.public_id}.jpg")
    end

    def large_path(book)
      root.join("#{book.public_id}.l.jpg")
    end

    # True when a fresh cached cover exists (the manifest's generation budget
    # only counts books for which this is false).
    def cached?(book)
      cover = Library.cover_path(book)
      file = path(book)
      large = large_path(book)
      File.exist?(cover) && File.exist?(file) && File.exist?(large) &&
        File.mtime(file) >= File.mtime(cover) && File.mtime(large) >= File.mtime(cover)
    end

    # Marker left when generation failed for the cover as it is now
    # (broken image, no libvips, result over MAX_BYTES), so the manifest does
    # not spend a budget slot and a libvips run on the same book every request.
    def failure_marker(book)
      root.join("#{book.public_id}.failed")
    end

    # The marker's content is the source cover's mtime; a replaced cover has a
    # different mtime, so it is tried again.
    def known_failure?(book)
      cover = Library.cover_path(book)
      marker = failure_marker(book)
      File.exist?(cover) && File.exist?(marker) && File.read(marker) == mtime_token(cover)
    rescue SystemCallError
      false
    end

    def mtime_token(cover)
      time = File.mtime(cover)
      "#{time.to_i}.#{time.nsec}"
    end

    # Generates (or refreshes) the cached covers and returns the path of the
    # requested rendition (the 240x320 thumbnail, or with `large: true` the
    # 480x720 one); nil without a cover, when generation fails, when the cover
    # is blank, or when a result is over MAX_BYTES. Both renditions are made
    # together so a book never has one without the other. Bytes are written to
    # private temp names and renamed into place, so a reader (a cover GET,
    # another manifest request hashing the file) never sees a half-written
    # file and the announced sha always matches what is served.
    def ensure(book, large: false)
      cover = Library.cover_path(book)
      return nil unless File.exist?(cover)

      file = path(book)
      big = large_path(book)
      wanted = large ? big : file
      return wanted if cached?(book) && File.size(file) <= MAX_BYTES && File.size(big) <= MAX_BYTES
      return nil if known_failure?(book)

      FileUtils.mkdir_p(root)
      token = mtime_token(cover)
      suffix = SecureRandom.hex(6)
      temp = root.join("#{book.public_id}.#{suffix}.tmp.jpg")
      large_temp = root.join("#{book.public_id}.#{suffix}.l.tmp.jpg")
      ImageProcessing::Vips
        .source(cover.to_s)
        .resize_to_limit(WIDTH, HEIGHT, size: :down)
        .colourspace("b-w")
        .convert("jpg")
        .saver(quality: QUALITY, strip: true, interlace: false)
        .call(destination: temp.to_s)

      if blank?(temp)
        discard(temp, large_temp, file, big)
        remember_failure(book, token)
        return nil
      end

      render_large(cover, large_temp)
      if File.size(temp) > MAX_BYTES || File.size(large_temp) > MAX_BYTES
        discard(temp, large_temp, file, big)
        remember_failure(book, token)
        return nil
      end
      File.rename(large_temp, big)
      File.rename(temp, file)
      FileUtils.rm_f(failure_marker(book))
      wanted
    rescue LoadError, StandardError => error
      # No libvips (dev host) or a broken cover: the manifest simply lists
      # `cover: null`; everything else still works.
      discard(temp, large_temp, file, big) if temp
      remember_failure(book, token) if token
      Rails.logger.warn("home cover generation failed for #{book.public_id}: #{error.message}")
      nil
    end

    # The large rendition, retried once at a lower quality if it is over
    # MAX_BYTES (the caller rejects it if it still is).
    def render_large(cover, destination)
      [ LARGE_QUALITY, LARGE_FALLBACK_QUALITY ].each do |quality|
        ImageProcessing::Vips
          .source(cover.to_s)
          .resize_to_limit(LARGE_WIDTH, LARGE_HEIGHT, size: :down)
          .colourspace("b-w")
          .convert("jpg")
          .saver(quality: quality, strip: true, interlace: false)
          .call(destination: destination.to_s)
        break if File.size(destination) <= MAX_BYTES
      end
    end

    # Mean luminance of a grayscale JPEG, 0.0 (black) to 1.0 (white).
    def luminance(file)
      Vips::Image.new_from_file(file.to_s).avg / 255.0
    end

    def blank?(file)
      luminance(file) >= BLANK_LUMINANCE
    end

    def discard(*files)
      files.compact.each { |file| FileUtils.rm_f(file) }
    end

    def remember_failure(book, token)
      File.write(failure_marker(book), token)
    rescue SystemCallError
      nil
    end

    # { sha256:, size: } of the cached bytes of one rendition (the thumbnail, or
    # with `large: true` the large one), or nil when there is nothing usable. The daemon verifies exactly these two values.
    def summary(book, large: false)
      file = HomeCovers.ensure(book, large: large)
      return nil unless file

      size = File.size(file)
      return nil if size.zero? || size > MAX_BYTES

      { sha256: Digest::SHA256.file(file).hexdigest, size: size }
    end
  end
end
