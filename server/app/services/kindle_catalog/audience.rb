module KindleCatalog
  # Who a catalog answer is for, and so which books it may name. The reader the
  # Kindle says is using it (nil: nobody) sees the whole library, unless they
  # are a child: then only ChildCatalog's books exist, and a hidden one is
  # answered like one that is not in the library.
  #
  # This is the only place in the catalog that starts a query from Book, and
  # everything that reads books takes an audience as a required argument: a
  # forgotten one is an error, never a book too many.
  class Audience
    attr_reader :reader

    def initialize(reader) = @reader = reader

    def child? = reader&.child? || false

    def books = child? ? ChildCatalog.books(reader) : Book.all

    def find(public_id) = books.find_by(public_id: public_id)

    # A list of books made elsewhere (a smart shelf), without what is hidden.
    def within(relation) = child? ? relation.where(id: books.select(:id)) : relation

    def deliveries(device) = child? ? device.deliveries.where(book_id: books.select(:id)) : device.deliveries

    # The highlights and notes there are to read: the household's, and for a
    # child only what they marked themselves, in their books.
    def annotations
      child? ? Annotation.where(user_id: reader.id, book_id: books.select(:id)) : Annotation.all
    end

    def search(query, scope)
      Book.search(query, scope: scope, marks: :plain, within: (books if child?))
    end
  end
end
