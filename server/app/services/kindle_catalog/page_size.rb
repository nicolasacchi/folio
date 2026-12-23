module KindleCatalog
  # How much one screen holds: the rows of a list page, the book rows of the
  # front page, and the characters of a book's description. A Kindle that
  # draws Folio over the whole screen has room for more and asks for it with
  # `rows=9`; every other request gets the standard size. The size belongs to
  # the request, so it is passed down to whatever cuts a page, and nothing that
  # is cached (Index, Picks) depends on it.
  class PageSize < Data.define(:list_rows, :front_rows, :blurb)
    STANDARD = new(list_rows: 8, front_rows: 5, blurb: 600)
    TALL = new(list_rows: 9, front_rows: 6, blurb: 900)

    # rows: the request's `rows` as it came, or nil. Only "9" asks for the
    # tall size; any other value counts as absent.
    def self.for(rows) = rows == "9" ? TALL : STANDARD
  end
end
