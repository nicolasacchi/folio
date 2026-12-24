# What a parent says about a book for one child (see ChildCatalog): shown to
# them, or hidden from them, whatever its category. An author or a series can
# be said in one go, for the books it has now; the marks are still per book, so
# a later book by that author is not in it.
class ChildBooksController < ApplicationController
  # user_id: the child. allowed: true shows, false hides. Then one of book_id,
  # author or series.
  def create
    child = User.children.find(params.expect(:user_id))
    allowed = ActiveModel::Type::Boolean.new.cast(params.expect(:allowed))
    books = named_books
    mark(child, books, allowed)
    redirect_back fallback_location: root_path, notice: notice_for(child, books, allowed), status: :see_other
  end

  # The book goes back to what its category and its owner say.
  def destroy
    mark = ChildBook.find(params.expect(:id))
    mark.destroy!
    redirect_back fallback_location: book_path(mark.book),
      notice: "“#{mark.book.title}” is back to what its shelf says for #{mark.user.name}.", status: :see_other
  end

  private

  def named_books
    if params[:book_id].present? then [ Book.find(params[:book_id]) ]
    elsif params[:author].present? then Book.where(author: params[:author].to_s).to_a
    else Book.where(series: params.expect(:series)).to_a
    end
  end

  # One statement however many books, then one touch of the child, which is
  # what the Kindle's probe follows (Device#queue_version).
  def mark(child, books, allowed)
    return if books.empty?

    ChildBook.transaction do
      ChildBook.upsert_all(books.map { |book| { user_id: child.id, book_id: book.id, allowed: allowed } },
                           unique_by: %i[user_id book_id])
      child.touch
    end
  end

  def notice_for(child, books, allowed)
    what = books.one? ? "“#{books.first.title}”" : helpers.pluralize(books.size, "book")
    allowed ? "#{child.name} now sees #{what}." : "#{what} hidden from #{child.name}."
  end
end
