module KindleCatalog
  # Highlights and notes, read-only, four to a page: all of them, or one
  # book's. Needs the device's catalog_notes switch (checked by Screen).
  # Bookmarks have no content and are never listed. A Kindle told about more
  # than one reader is also told who made each.
  module Notes
    PER_PAGE = 4
    EMPTY = "No highlights or notes have reached Folio yet.".freeze

    module_function

    def call(device, public_id, page)
      book = nil
      if public_id
        book = Book.find_by(public_id: public_id)
        raise NotFound unless book
      end

      relation = scope(book)
      total = relation.count
      pages = [ (total + PER_PAGE - 1) / PER_PAGE, 1 ].max
      page = page.clamp(1, pages)
      named = ReaderProfiles.readers(device).many?
      items = relation.includes(named ? %i[book user] : :book).limit(PER_PAGE).offset((page - 1) * PER_PAGE)
                      .map { |row| item(row, book, named) }

      key = book ? "notes:#{book.public_id}" : "notes"
      up = book ? { k: "book:#{book.public_id}", label: "Book" } : Screen::FRONT
      Screen.envelope(screen: "text", key: key, title: book ? book.title : "Notes",
                      meta: Text.count_words(total, "note"), up: up)
        .merge(page: page, pages: pages, total: total, empty: total.zero? ? EMPTY : nil, items: items)
    end

    # The annotations of the whole household (or of one book) that carry text.
    def scope(book = nil)
      relation = Annotation.where(kind: %w[highlight note]).with_content.recent
      book ? relation.where(book_id: book.id) : relation
    end

    def item(row, only_book, named)
      highlight = row.kind == "highlight"
      { kind: row.kind,
        quote: highlight ? Text.clean(row.content, 400) : nil,
        note: highlight ? Text.clean(row.note, 200).presence : Text.clean(row.content, 200),
        source: only_book ? nil : Text.clean(row.book&.title || row.raw_title, 200),
        book: row.book&.public_id,
        where: Text.clean(row.location_label, 60).presence,
        when: row.added_at&.to_i,
        who: named ? Text.clean(row.user&.name, User::NAME_MAX).presence : nil }
    end
  end
end
