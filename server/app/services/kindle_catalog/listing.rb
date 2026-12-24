module KindleCatalog
  # Every screen of template `list`: books by newest, title letter, author,
  # series, category or shelf, the navigation lists that lead to them, search
  # results, "This Kindle" and a reader's picks, all of the books `audience`
  # may see. `size` (PageSize) says how many rows a page has.
  module Listing
    SEARCH_LIMIT = 40
    DEVICE_DELIVERED = 20
    NOTHING_HERE = "Nothing here yet.".freeze
    NO_MATCH = "Nothing in Folio matches those words. Try fewer words, or a name.".freeze

    module_function

    def call(device, name, arg, page, query, audience, size)
      case name
      when "new" then no_arg(arg) { newest(device, audience, page, size) }
      when "uncat" then no_arg(arg) { uncategorized(device, audience, page, size) }
      when "shelves" then no_arg(arg) { shelves(audience, page, size) }
      when "device" then no_arg(arg) { this_kindle(device, audience, page, size) }
      when "search", "fulltext" then no_arg(arg) { search(device, audience, name, query, page, size) }
      when "all" then titles(device, audience, letter(arg), page, size)
      when "authors" then names(:author, audience, letter(arg), page, size)
      when "series" then names(:series, audience, letter(arg), page, size)
      when "author" then author(device, audience, arg, page, size)
      when "ser" then series(device, audience, arg, page, size)
      when "cat" then category(device, audience, arg, page, size)
      when "catall" then everything_under(device, audience, arg, page, size)
      when "shelf" then shelf(device, audience, arg, page, size)
      else raise NotFound
      end
    end

    def no_arg(arg)
      raise NotFound if arg

      yield
    end

    def letter(arg)
      raise NotFound unless arg.to_s.match?(Keys::LETTER)

      arg
    end

    # ---- books ----------------------------------------------------------

    def newest(device, audience, page, size)
      books = audience.books.order(created_at: :desc, id: :desc)
      books_list(device, books, key: "new", title: "New in Folio", up: Screen::FRONT, page: page, size: size)
    end

    def titles(device, audience, letter, page, size)
      books = audience.books.where("#{Grid::TITLE_LETTER_SQL} = ?", letter).order(Arel.sql("lower(title)"), :id)
      raise NotFound unless books.exists?

      books_list(device, books, key: "all:#{letter}", title: "Books: #{Keys.letter_label(letter)}",
                 up: { k: "all", label: "All books" }, page: page, size: size)
    end

    def author(device, audience, digest, page, size)
      name = Index.name_for(:author, digest, audience) if digest.to_s.match?(Keys::DIGEST)
      raise NotFound unless name

      books = audience.books.where(author: name).order(*series_order)
      books_list(device, books, key: "author:#{digest}", title: name,
                 up: { k: "authors:#{Keys.letter_for(name)}", label: "Authors" }, page: page, size: size,
                 context: :author)
    end

    def series(device, audience, digest, page, size)
      name = Index.name_for(:series, digest, audience) if digest.to_s.match?(Keys::DIGEST)
      raise NotFound unless name

      books = audience.books.where(series: name).order(:series_index, Arel.sql("lower(title)"), :id)
      books_list(device, books, key: "ser:#{digest}", title: name,
                 up: { k: "series:#{Keys.letter_for(name)}", label: "Series" }, page: page, size: size,
                 context: :series)
    end

    def uncategorized(device, audience, page, size)
      books = audience.books.where(category: [ nil, "" ]).order(created_at: :desc, id: :desc)
      books_list(device, books, key: "uncat", title: "Uncategorized", up: { k: "shelves", label: "Shelves" },
                 page: page, size: size)
    end

    def everything_under(device, audience, arg, page, size)
      root, sub = Keys.category_parts(arg)
      raise NotFound if root.nil? || sub

      books = audience.books.in_category_root(root).order(created_at: :desc, id: :desc)
      raise NotFound unless books.exists?

      books_list(device, books, key: "catall:#{root}", title: "All of #{Library::Taxonomy.label_for(root)}",
                 up: { k: "cat:#{root}", label: Library::Taxonomy.label_for(root) }, page: page, size: size)
    end

    # A child is not told of a shelf that holds none of their books.
    def shelf(device, audience, digest, page, size)
      shelf = SmartShelf.all.find { |row| Keys.digest("shelf", row.name) == digest } if digest.to_s.match?(Keys::DIGEST)
      raise NotFound unless shelf

      books = audience.within(shelf.books)
      raise NotFound if audience.child? && !books.exists?

      books_list(device, books.reorder(created_at: :desc, id: :desc), key: "shelf:#{digest}",
                 title: shelf.name, up: { k: "shelves", label: "Shelves" }, page: page, size: size)
    end

    # series, then number in the series, then title; books with no series last.
    def series_order
      [ Arel.sql("(series IS NULL OR series = '')"), Arel.sql("lower(series)"), :series_index,
        Arel.sql("lower(title)"), :id ]
    end

    def books_list(device, relation, key:, title:, up:, page:, size:, context: :default)
      total = relation.count
      slice, page, pages = paginate(relation, total, page, size)
      envelope = Screen.envelope(screen: "list", key: key, title: title, meta: Text.count_words(total, "book"), up: up)
      envelope.merge(page_fields(page, pages, total, total.zero? ? NOTHING_HERE : nil))
              .merge(rows: Rows.books(slice, device, context: context))
    end

    # ---- navigation -----------------------------------------------------

    def names(kind, audience, letter, page, size)
      index = kind == :author ? Index.authors(audience) : Index.series(audience)
      found = index.select { |name, _| Keys.letter_for(name) == letter }
        .sort_by { |name, _| [ ActiveSupport::Inflector.transliterate(name, "?").downcase, name ] }
      raise NotFound if found.empty?

      noun = kind == :author ? "author" : "series"
      slice, page, pages = paginate(found, found.size, page, size)
      prefix = kind == :author ? "author" : "ser"
      rows = slice.map { |name, count| Rows.nav("#{prefix}:#{Keys.digest(kind.to_s, name)}", name, Text.count_words(count, "book")) }
      group = kind == :author ? "authors" : "series"
      label = kind == :author ? "Authors" : "Series"
      Screen.envelope(screen: "list", key: "#{group}:#{letter}", title: "#{label}: #{Keys.letter_label(letter)}",
                      meta: Text.count_words(found.size, noun), up: { k: group, label: label })
        .merge(page_fields(page, pages, found.size, nil)).merge(rows: rows)
    end

    # Category roots, then smart shelves (for a child, the ones with a book of
    # theirs on them).
    def shelves(audience, page, size)
      smart = SmartShelf.ordered.to_a
      smart.select! { |shelf| audience.within(shelf.books).exists? } if audience.child?
      uncategorized = uncategorized_count(audience)
      entries = category_entries(audience)
      entries << { k: "uncat", label: "Uncategorized", count: uncategorized } if uncategorized.positive?
      entries.concat(smart.map { |shelf| { shelf: shelf } })
      slice, page, pages = paginate(entries, entries.size, page, size)
      rows = slice.map do |entry|
        if entry[:shelf]
          shelf = entry[:shelf]
          Rows.nav("shelf:#{Keys.digest("shelf", shelf.name)}", shelf.name,
                   Text.count_words(audience.within(shelf.books).count, "book"))
        else
          Rows.nav(entry[:k], entry[:label], Text.count_words(entry[:count], "book"))
        end
      end
      Screen.envelope(screen: "list", key: "shelves", title: "Shelves", meta: Text.count_words(entries.size, "shelf"),
                      up: Screen::FRONT)
        .merge(page_fields(page, pages, entries.size, entries.empty? ? NOTHING_HERE : nil)).merge(rows: rows)
    end

    # cat:<root> is a list of its sub-shelves ("All of <root>" first) when it
    # has any, else the books themselves; cat:<root>.<sub> is one category.
    def category(device, audience, arg, page, size)
      root, sub = Keys.category_parts(arg)
      raise NotFound unless root

      return sub_category(device, audience, root, sub, page, size) if sub

      tree = category_tree(audience)
      node = tree[root]
      raise NotFound unless node

      if node[:subs].empty?
        books = audience.books.in_category_root(root).order(created_at: :desc, id: :desc)
        return books_list(device, books, key: "cat:#{root}", title: node[:label],
                          up: { k: "shelves", label: "Shelves" }, page: page, size: size)
      end

      entries = [ { k: "catall:#{root}", label: "All of #{node[:label]}", count: node[:total] } ] + node[:subs]
      slice, page, pages = paginate(entries, entries.size, page, size)
      rows = slice.map { |entry| Rows.nav(entry[:k], entry[:label], Text.count_words(entry[:count], "book")) }
      Screen.envelope(screen: "list", key: "cat:#{root}", title: node[:label],
                      meta: Text.count_words(node[:total], "book"), up: { k: "shelves", label: "Shelves" })
        .merge(page_fields(page, pages, entries.size, nil)).merge(rows: rows)
    end

    def sub_category(device, audience, root, sub, page, size)
      stored = "#{root}/#{sub}"
      books = audience.books.in_category(stored).order(created_at: :desc, id: :desc)
      raise NotFound unless books.exists?

      books_list(device, books, key: "cat:#{root}.#{sub}", title: Library::Taxonomy.sub_label_for(root, sub),
                 up: { k: "cat:#{root}", label: Library::Taxonomy.label_for(root) }, page: page, size: size)
    end

    # root => { label:, total:, subs: [{ k:, label:, count: }] }, in taxonomy
    # order. A category whose key would not pass kindled's rule is left out.
    def category_tree(audience)
      by_root = Hash.new(0)
      subs = Hash.new { |hash, root| hash[root] = {} }
      Index.category_counts(audience).each do |category, count|
        next if category.blank?

        root, sub = category.split("/", 2)
        next unless Keys.category_parts(Keys.category_arg(category)) && sendable_category?(root, sub)

        by_root[root] += count
        subs[root][sub] = count if sub
      end

      known = Library::Taxonomy.categories.keys
      roots = (known & by_root.keys) + (by_root.keys - known).sort
      roots.to_h do |root|
        known_subs = Library::Taxonomy.subs_for(root).keys
        ordered = (known_subs & subs[root].keys) + (subs[root].keys - known_subs).sort
        [ root, { label: Library::Taxonomy.label_for(root), total: by_root[root],
                  subs: ordered.map { |sub| { k: "cat:#{root}.#{sub}", label: Library::Taxonomy.sub_label_for(root, sub),
                                              count: subs[root][sub] } } } ]
      end
    end

    def sendable_category?(root, sub)
      Keys.sendable?("cat:#{[ root, sub ].compact.join(".")}")
    end

    def category_entries(audience)
      category_tree(audience).map { |root, node| { k: "cat:#{root}", label: node[:label], count: node[:total] } }
    end

    def uncategorized_count(audience)
      counts = Index.category_counts(audience)
      counts.fetch(nil, 0) + counts.fetch("", 0)
    end

    # ---- search ---------------------------------------------------------

    def search(device, audience, name, query, page, size)
      fulltext = name == "fulltext"
      return search_envelope(name, "Search", [], 1, 1, 0, "Type a word or two first.") if query.blank?

      hits = audience.search(query, fulltext ? :all : :metadata).first(SEARCH_LIMIT)
      slice, page, pages = paginate(hits, hits.size, page, size)
      books = slice.map(&:book)
      rows = Rows.books(books, device)
      rows.zip(slice).each { |row, hit| row[:snippet] = Text.snippet_pairs(hit.snippet) if fulltext }
      shown = Text.clean(query, 80)
      title = if hits.empty?
        "No results for \"#{shown}\""
      else
        "#{hits.size} #{hits.size == 1 ? "result" : "results"} for \"#{shown}\""
      end
      title += " in text" if fulltext
      search_envelope(name, title, rows, page, pages, hits.size, hits.empty? ? NO_MATCH : nil)
    end

    def search_envelope(name, title, rows, page, pages, total, empty)
      Screen.envelope(screen: "list", key: name, title: title, up: Screen::FRONT)
        .merge(page_fields(page, pages, total, empty)).merge(rows: rows)
    end

    # ---- this Kindle ----------------------------------------------------

    # On the way first, then being removed, then the last 20 delivered.
    def this_kindle(device, audience, page, size)
      deliveries = audience.deliveries(device)
      waiting = deliveries.pending.includes(:book).order(:created_at, :id).to_a
      removing = deliveries.evict_requested.includes(:book).order(evict_requested_at: :desc).to_a
      delivered = deliveries.on_device.includes(:book).order(delivered_at: :desc, id: :desc)
        .limit(DEVICE_DELIVERED).to_a
      entries = waiting + removing + delivered
      slice, page, pages = paginate(entries, entries.size, page, size)
      meta = [ ("#{waiting.size} on the way" if waiting.any?),
               ("#{removing.size} being removed" if removing.any?) ].compact.join(" · ").presence
      Screen.envelope(screen: "list", key: "device", title: "This Kindle", meta: meta, up: Screen::FRONT)
        .merge(page_fields(page, pages, entries.size, entries.empty? ? "Nothing on the way, and nothing delivered yet." : nil))
        .merge(rows: Rows.books(slice.map(&:book), device))
    end

    # ---- for a reader ---------------------------------------------------

    # `foryou`: the reader's picks (Picks, up to 24), best first. For nobody
    # the list is empty.
    def for_you(device, audience, page, size)
      reader = audience.reader
      picks = reader ? Picks.books(audience, device) : []
      books_list(device, picks, key: "foryou", title: reader ? Picks.title(reader) : "For you", up: Screen::FRONT,
                 page: page, size: size)
    end

    # ---- paging ---------------------------------------------------------

    # [the rows of the page, the page (clamped to the last), the page count].
    def paginate(source, total, page, size)
      per_page = size.list_rows
      pages = [ (total + per_page - 1) / per_page, 1 ].max
      page = page.clamp(1, pages)
      offset = (page - 1) * per_page
      slice = source.is_a?(Array) ? (source.slice(offset, per_page) || []) : source.limit(per_page).offset(offset).to_a
      [ slice, page, pages ]
    end

    def page_fields(page, pages, total, empty)
      { page: page, pages: pages, total: total, empty: empty }
    end
  end
end
