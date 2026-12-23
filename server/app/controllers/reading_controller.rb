# Reading activity: per-user web positions plus household Kindle
# ReadingState rows (physical devices only; one per reader of a book on a
# Kindle, shown with the reader's name).
class ReadingController < ApplicationController
  def index
    @web_opened_count = Current.user.reader_positions.select(:book_id).distinct.count
    @web_finished_count = Current.user.reader_positions
      .where("percent > ?", Book::READING_FINISHED_THRESHOLD)
      .select(:book_id).distinct.count

    @web_positions = Current.user.reader_positions
      .includes(book: :book_files)
      .order(updated_at: :desc)
      .limit(100)

    kindle_states = ReadingState.joins(:device).merge(Device.physical)
      .includes(:device, :user, book: :book_files)
      .order(content_mtime: :desc)
      .limit(600)
    @by_book = kindle_states.group_by(&:book).first(200)
    @kindle_book_count = @by_book.size

    load_history
  end

  private

  # Derived stats (see ReadingHistory) over the samples this user may see:
  # the Kindle samples that are theirs or nobody's, plus their own web ones.
  def load_history
    @history = ReadingHistory.cached(Current.user)
    return if @history.empty?

    @recent_sessions = @history.recent_sessions(10)
    @finished_books = @history.finished_books.first(12)
    @device_splits = @history.per_device
    book_ids = (@recent_sessions.map(&:book_id) + @finished_books.map(&:book_id)).uniq
    @history_books = Book.where(id: book_ids).includes(:book_files).index_by(&:id)
    @history_devices = Device.where(id: @device_splits.map(&:device_id)).index_by(&:id)
    @started_count = @history.started.size
    @finished_count = @history.finished.size
  end
end
