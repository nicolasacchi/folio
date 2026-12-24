module KindleCatalog
  # One screen of the Kindle catalog, as the JSON the device draws. The key
  # says which (`front`, `new`, `authors:m`, `book:<id>`, ...), see the table in
  # DESIGN's section 7.2 and docs/folio-architecture.html. Everything is read
  # for `device` alone; nothing here writes. `audience` (Audience) is who is
  # using the Kindle. For a child every screen is of the books they may see;
  # for any other reader four screens differ from the ones for nobody: the
  # front page's first section, `foryou`, what a book page says about whose
  # the book is, and whose notes the household's list starts with. `size`
  # (PageSize) is how much a list, the front page and a book's description
  # hold; grids and notes are the same in every size. `choosing`: the Kindle
  # can draw the choice of whose notes are listed (see Notes).
  #
  #   KindleCatalog::Screen.call(device: device, audience: KindleCatalog::Audience.new(nil), key: "new", page: "2")
  #
  # Raises NotFound (an unknown key, letter, digest or book) and NotesOff.
  module Screen
    FRONT = { k: "front", label: "Catalog" }.freeze
    MAX_PAGE = 999

    module_function

    def call(device:, audience:, key: nil, page: nil, query: nil, size: PageSize::STANDARD, choosing: false)
      key = key.is_a?(String) && key.present? ? key : "front"
      name, arg = Keys.parse(key)
      raise NotFound unless name

      page = page.to_s.match?(/\A\d{1,6}\z/) ? page.to_i.clamp(1, MAX_PAGE) : 1
      raise NotesOff if name == "notes" && !device.catalog_notes?

      case name
      when "front" then front(device, arg, audience, size)
      when "book" then BookScreen.call(device, public_id(arg), audience, size)
      when "foryou" then for_you(device, arg, audience, page, size)
      when "notes" then Notes.call(device, arg, page, audience: audience, choosing: choosing)
      when "authors", "series", "all"
        arg ? Listing.call(device, name, arg, page, nil, audience, size) : Grid.call(name, audience)
      else Listing.call(device, name, arg, page, Text.query(query), audience, size)
      end
    end

    def front(device, arg, audience, size)
      raise NotFound if arg

      Front.call(device, audience, size)
    end

    def for_you(device, arg, audience, page, size)
      raise NotFound if arg

      Listing.for_you(device, audience, page, size)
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
