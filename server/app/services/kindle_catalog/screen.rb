module KindleCatalog
  # One screen of the Kindle catalog, as the JSON the device draws. The key
  # says which (`front`, `new`, `authors:m`, `book:<id>`, ...), see the table in
  # DESIGN's section 7.2 and docs/folio-architecture.html. Everything is read
  # for `device` alone; nothing here writes. `reader` is the user the Kindle
  # says is using it (nil: nobody), which changes three screens: the front
  # page's first section, `foryou`, and what a book page says about whose the
  # book is.
  #
  #   KindleCatalog::Screen.call(device: device, key: "new", page: "2", query: nil)
  #
  # Raises NotFound (an unknown key, letter, digest or book) and NotesOff.
  module Screen
    FRONT = { k: "front", label: "Catalog" }.freeze
    MAX_PAGE = 999

    module_function

    def call(device:, key: nil, page: nil, query: nil, reader: nil)
      key = key.is_a?(String) && key.present? ? key : "front"
      name, arg = Keys.parse(key)
      raise NotFound unless name

      page = page.to_s.match?(/\A\d{1,6}\z/) ? page.to_i.clamp(1, MAX_PAGE) : 1
      raise NotesOff if name == "notes" && !device.catalog_notes?

      case name
      when "front" then front(device, arg, reader)
      when "book" then BookScreen.call(device, public_id(arg), reader)
      when "foryou" then for_you(device, arg, reader, page)
      when "notes" then Notes.call(device, arg && public_id(arg), page)
      when "authors", "series", "all"
        arg ? Listing.call(device, name, arg, page, nil) : Grid.call(name)
      else Listing.call(device, name, arg, page, Text.query(query))
      end
    end

    def front(device, arg, reader)
      raise NotFound if arg

      Front.call(device, reader)
    end

    def for_you(device, arg, reader, page)
      raise NotFound if arg

      Listing.for_you(device, reader, page)
    end

    def public_id(arg)
      raise NotFound unless arg.to_s.match?(Keys::PUBLIC_ID)

      arg
    end

    # The fields every screen carries.
    def envelope(screen:, key:, title:, meta: nil, up: nil)
      { ok: true, v: 1, screen: screen, key: key, title: Text.clean(title, 200), meta: meta && Text.clean(meta, 120),
        up: up && { k: up[:k], label: Text.clean(up[:label], 120) } }
    end
  end
end
