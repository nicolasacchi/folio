# Which books a child sees. The one definition: the Kindle catalog
# (KindleCatalog::Audience), the manifest (`home.children`), the highlight of
# the day and what a parent reviews on the website all ask here.
#
# In: the books of the child's categories, the ones a parent added, and the
# child's own (any delivery that is or was theirs, so that a book does not
# vanish when it leaves the Kindle). Out, whatever else is true: the ones a
# parent hid.
module ChildCatalog
  module_function

  def books(child)
    marks = child.child_books
    Book.where(category: child.child_categories)
      .or(Book.where(id: marks.where(allowed: true).select(:book_id)))
      .or(Book.where(id: Delivery.where(user_id: child.id).select(:book_id)))
      .where.not(id: marks.where(allowed: false).select(:book_id))
  end

  # { book id => [ "5" ] }: the ids, as the Kindle knows readers, of the
  # children each of these books suits. Books that suit no child are left out.
  # One query per child, however many books.
  def children_by_book(book_ids)
    User.children.order(:id).each_with_object({}) do |child, found|
      books(child).where(id: book_ids).pluck(:id).each { |id| (found[id] ||= []) << ReaderProfiles.id_of(child) }
    end
  end

  # Why a book is in a child's catalog, or is not: :hidden or :added (a parent
  # said so), :category, :own, or nil for a book that is simply not in it.
  # `mark` is the parent's word (the ChildBook), when there is one.
  def standing(child, book, mark)
    if mark then mark.allowed? ? :added : :hidden
    elsif child.child_categories.include?(book.category) then :category
    elsif Delivery.exists?(user_id: child.id, book_id: book.id) then :own
    end
  end
end
