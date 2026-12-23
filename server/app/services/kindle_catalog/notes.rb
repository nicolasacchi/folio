module KindleCatalog
  # Highlights and notes, read-only, four to a page: all of them, or one
  # book's. Needs the device's catalog_notes switch (checked by Screen).
  # Bookmarks have no content and are never listed. A Kindle told about more
  # than one reader is also told who made each.
  #
  # A Kindle that can draw it (`choosing`) also gets the choice of whose are
  # listed: everybody's, or those of one of the readers who made any. The key
  # carries what was chosen (`notes:3`, `notes:<book>.3`, `all` for
  # everybody), so it holds through paging, and into a book and back, wherever
  # the key does. There is no choice where it would change nothing: a single
  # maker, readers the Kindle is not told about.
  #
  # A child reads only what they marked themselves (Audience#annotations), and
  # is never told that anybody else made notes.
  module Notes
    PER_PAGE = 4
    EMPTY = "No highlights or notes have reached Folio yet.".freeze
    EVERYBODY = "all".freeze
    WHO = /\A(?:#{EVERYBODY}|[0-9]{1,9})\z/

    module_function

    def call(device, arg, page, audience:, choosing: false)
      public_id, who = parse(arg)
      book = nil
      if public_id
        book = audience.find(public_id)
        raise NotFound unless book
      end

      relation = scope(audience, book)
      counts = relation.reorder(nil).group(:user_id).count
      readers = ReaderProfiles.readers(device)
      named = readers.many?
      choosing &&= !audience.child?
      makers = choosing && named && counts.size > 1 ? readers.select { |maker| counts.key?(maker.id) } : []
      chosen = chosen(makers, who, book, audience.reader)
      relation = relation.where(user_id: chosen.id) if chosen

      total = chosen ? counts[chosen.id] : counts.values.sum
      pages = [ (total + PER_PAGE - 1) / PER_PAGE, 1 ].max
      page = page.clamp(1, pages)
      items = relation.includes(named ? %i[book user] : :book).limit(PER_PAGE).offset((page - 1) * PER_PAGE)
                      .map { |row| item(row, book, named) }

      up = book ? { k: "book:#{book.public_id}", label: "Book" } : Screen::FRONT
      Screen.envelope(screen: "text", key: key(book, makers.any? ? id_of(chosen) : nil),
                      title: book ? book.title : "Notes", meta: Text.count_words(total, "note"), up: up)
        .merge(page: page, pages: pages, total: total, empty: total.zero? ? EMPTY : nil,
               choice: choice(book, makers, chosen, counts), items: items)
    end

    # The annotations the audience may read (or those of one book) that carry
    # text.
    def scope(audience, book = nil)
      relation = audience.annotations.where(kind: %w[highlight note]).with_content.recent
      book ? relation.where(book_id: book.id) : relation
    end

    # [ a book's public id or nil, whose or nil ] of what follows `notes:`.
    def parse(arg)
      return [ nil, nil ] if arg.nil?

      public_id, who = arg.match?(WHO) ? [ nil, arg ] : arg.split(".", 2)
      raise NotFound unless public_id.nil? || public_id.match?(Keys::PUBLIC_ID)
      raise NotFound unless who.nil? || who.match?(WHO)

      [ public_id, who ]
    end

    def key(book, who)
      [ "notes", [ book&.public_id, who ].compact.join(".").presence ].compact.join(":")
    end

    # Whose notes are listed: one of the makers, or nil for everybody's (also
    # for a reader who has none any more).
    #
    # Nothing chosen yet, the household's list starts with the notes of whoever
    # is reading, like the rest of their Folio Home. A book's starts with
    # everybody's: the link that leads there says how many those are, and what
    # another reader marked in the same book is why one looks.
    def chosen(makers, who, book, reader)
      return makers.find { |maker| id_of(maker) == who } if who

      makers.find { |maker| maker == reader } unless book
    end

    def id_of(maker) = maker ? ReaderProfiles.id_of(maker) : EVERYBODY

    # Everybody and then each maker, with how many there are of each.
    def choice(book, makers, chosen, counts)
      return [] if makers.empty?

      [ nil, *makers ].map do |maker|
        { k: key(book, id_of(maker)), label: maker ? Text.clean(maker.name, User::NAME_MAX) : "Everybody",
          count: maker ? counts[maker.id] : counts.values.sum, on: maker == chosen }
      end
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
