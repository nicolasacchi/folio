# Works out where the page a reader left on the website sits in the Kindle's
# copy of the book (Reader::WebPlace), ahead of the Kindle asking for it.
class LocateWebPositionJob < ApplicationJob
  queue_as :default

  # The website saves after every page turn. The first save starts a window
  # and the job at its end looks at whatever page is the last by then.
  WINDOW = 20.seconds

  # Asks for a place to be worked out, once per window however often it is
  # saved, and only for a book on a Kindle that opens books there.
  def self.request(position)
    return unless position.variant == Reader::WebPlace::VARIANT && Reader::WebPlace.wanted?(position.book_id)
    return unless Rails.cache.write("locate-web-position/#{position.id}", true, unless_exist: true, expires_in: WINDOW)

    set(wait: WINDOW).perform_later(position.book_id, position.user_id)
  end

  def perform(book_id, user_id)
    position = Reader::WebPlace.places.find_by(book_id: book_id, user_id: user_id)
    file = position&.book&.kindle_file
    return unless file && Reader::WebPlace.stale?(position, file.delivery_sha256)

    Reader::WebPlace.locate!(position)
  end
end
