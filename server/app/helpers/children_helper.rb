module ChildrenHelper
  # The categories a child's catalog can start from, as [key, label, books]:
  # the ones the library has, and those already chosen for them. Books without
  # a category and the inbox are never offered: nobody has looked at them.
  def child_category_options(child)
    @library_category_counts ||= Book.where.not(category: [ nil, "", "_inbox" ]).group(:category).count
    (@library_category_counts.keys | child.child_categories)
      .map { |key| [ key, category_label(key), @library_category_counts.fetch(key, 0) ] }
      .sort_by { |_, label, _| label.downcase }
  end

  # Why a book is in a child's catalog, or is not, for the book page.
  def child_standing_text(standing, book)
    case standing
    when :hidden then "hidden by you"
    when :added then "added by you"
    when :category then "in the catalog (#{category_label(book.category)})"
    when :own then "in the catalog (sent to them)"
    else "not in the catalog"
    end
  end
end
