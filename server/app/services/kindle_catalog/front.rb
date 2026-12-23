module KindleCatalog
  # The front page: two sections (PageSize#front_rows book rows in all) and the
  # browse links.
  #
  # For nobody: "Next in your series" (at most two rows) and "New in Folio".
  # For a reader: "For <Name>" (at most three rows: the next books of that
  # reader's series, then picks like what they read, see Picks) and "New in
  # Folio". A section with no rows is left out. The first section's limits are
  # the same in every size: a longer page has more of "New in Folio".
  #
  # A child's front page has no link to the shelves: their catalog is small
  # enough for authors, series and titles.
  module Front
    NEXT_ROWS = 2
    PERSONAL_ROWS = 3
    # Series looked at, most recently delivered first.
    SERIES_LOOKED_AT = 10
    MORE_PICKS = { k: "foryou", label: "More for you" }.freeze

    module_function

    def call(device, audience, size)
      first = audience.reader ? personal(device, audience) : household(device, audience)
      shown = first ? first[:rows].map { |row| row[:id] } : []
      fresh = audience.books.where.not(public_id: shown).order(created_at: :desc, id: :desc)
        .limit(size.front_rows - shown.size).to_a
      sections = [
        first,
        section("New in Folio", { k: "new", label: "All new" }, Rows.books(fresh, device, context: :front_new))
      ].compact

      Screen.envelope(screen: "front", key: "front", title: "Catalog",
                      meta: Text.count_words(audience.books.count, "book"))
        .merge(fulltext: audience.books.where(has_fulltext: true).exists?, sections: sections,
               nav: nav(device, audience))
    end

    def household(device, audience)
      upcoming = next_in_series(device, audience, audience.deliveries(device).delivered)
      section("Next in your series", nil, Rows.books(upcoming, device, context: :front_series))
    end

    # The reader's own section. Their series are the ones with a book on this
    # Kindle that is theirs or shared (a shared book is everybody's; another
    # reader's is not). Picks are only ever read from the cache.
    def personal(device, audience)
      reader = audience.reader
      reached = audience.deliveries(device).delivered.where(user_id: [ reader.id, nil ])
      upcoming = next_in_series(device, audience, reached)
      picks = Picks.books(audience, device)
      suggested = (picks - upcoming).first(PERSONAL_ROWS - upcoming.size)
      rows = Rows.books(upcoming, device, context: :front_series) + Rows.books(suggested, device, context: :front_new)
      section(Picks.title(reader), picks.any? ? MORE_PICKS : nil, rows)
    end

    def section(title, more, rows)
      return nil if rows.empty?

      { title: Text.clean(title, 200), more: more, rows: rows }
    end

    # For each series with a book among `reached` (delivered deliveries of
    # this device), the audience's first book after the highest number
    # reached, unless the device already has that one (another reader's copy is
    # right there).
    def next_in_series(device, audience, reached)
      series = reached.joins(:book).where.not(books: { series: [ nil, "" ] })
        .where.not(books: { series_index: nil }).group("books.series")
        .order(Arel.sql("MAX(deliveries.delivered_at) DESC")).limit(SERIES_LOOKED_AT)
        .pluck("books.series", Arel.sql("MAX(books.series_index)"))
      held = device.deliveries.delivered.pluck(:book_id).to_set
      found = []
      series.each do |name, index|
        candidate = audience.books.where(series: name).where("series_index > ?", index)
          .order(:series_index, :id).includes(:book_files).limit(5).find { |book| sendable?(book) }
        found << candidate if candidate && !held.include?(candidate.id)
        break if found.size >= NEXT_ROWS
      end
      found
    end

    def sendable?(book)
      !book.external_entry? && !book.kindle_blocked_by_drm?
    end

    def nav(device, audience)
      links = [ [ "authors", "Authors" ], [ "series", "Series" ], [ "shelves", "Shelves" ], [ "all", "All books" ] ]
      links.delete_if { |key, _| key == "shelves" } if audience.child?
      links << [ "notes", "Notes" ] if device.catalog_notes?
      links << [ "device", "This Kindle" ]
      links.map { |key, label| { k: key, label: label } }
    end
  end
end
