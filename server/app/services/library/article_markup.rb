# Turns the HTML of an article into the XHTML of a chapter. It is written anew,
# element by element, from a short list: what is not on the list leaves only its
# text, or nothing (scripts, forms, players). Each element comes with the
# attributes named here and no other, and stands only where XHTML allows it, so
# that whatever a page does, the book is valid.
class Library::ArticleMarkup
  # Text with marks: what it is on the page => in the book.
  INLINE = %w[a abbr b bdi cite code del dfn em i ins kbd mark q s samp small strong sub sup u var]
    .index_with(&:itself).merge("acronym" => "abbr", "strike" => "s", "tt" => "code").freeze
  NOT_IN_ITSELF = %w[a dfn].freeze
  # The title of the book is the only h1.
  HEADINGS = { "h1" => "h2", "h2" => "h2", "h3" => "h3", "h4" => "h4", "h5" => "h5", "h6" => "h6" }.freeze
  CONTAINERS = %w[div article section main header footer aside address center details hgroup summary figcaption dt dd li]
    .index_with("div").merge("blockquote" => "blockquote").freeze
  BLOCKS = (HEADINGS.keys + CONTAINERS.keys + %w[p pre ul ol dl table figure hr]).freeze
  LEFT_OUT = %w[script style template noscript nav menu dialog input button select textarea label datalist option output
                progress meter svg canvas audio video iframe frame object embed applet map area annotation annotation-xml
                head title meta link base source track param].freeze

  # Pages load their pictures late, and keep the address here until then.
  LATE_SETS = %w[data-srcset data-lazy-srcset srcset].freeze
  LATE_ADDRESSES = %w[data-src data-lazy-src data-original].freeze
  # The width of picture to choose when a page offers several.
  WIDTH = 1200
  # One entry of a srcset. The address may have commas in it, but not at its end.
  SRCSET_ENTRY = /(\S*[^,\s])(?:\s+([\d.]+)([wx]))?\s*(?:,|\z)/

  NOT_IN_XML = /[^\t\n\r\u{20}-\u{D7FF}\u{E000}-\u{FFFD}\u{10000}-\u{10FFFF}]/

  # What is nested deeper becomes plain text in the element there: Calibre reads
  # no further than some 250 levels, and leaves the rest of the book out of the
  # Kindle copy without a word.
  MAX_DEPTH = 100

  # The most pictures of an article. The description stands for the others.
  MAX_PICTURES = 40

  def self.printable(text) = text.gsub(NOT_IN_XML, "")

  # Text for one line, or nil.
  def self.line(text) = printable(text.to_s).squish.presence

  # Not indented: that would show in the programs.
  def self.xml(node)
    options = Nokogiri::XML::Node::SaveOptions
    node.to_xml(save_with: options::AS_XML | options::NO_DECLARATION, encoding: "UTF-8")
  end

  # Puts its description in the place of a picture that cannot be had, or takes
  # it out with all that is empty without it. Where a link leads stays.
  def self.without_picture(img)
    alt = img["alt"]
    return img.replace(img.document.create_text_node("[#{alt}]")) if alt.present?

    parent = img.parent
    img.remove
    while parent.name.in?(EMPTY_IS_NOTHING) && parent.parent.element? && empty?(parent) &&
        parent.at_xpath("descendant-or-self::*[@id]").nil?
      empty, parent = parent, parent.parent
      empty.remove
    end
  end

  def self.empty?(node) = node.text.blank? && node.at_xpath(".//img | .//hr").nil?

  EMPTY_IS_NOTHING = (INLINE.values + HEADINGS.values + %w[div blockquote p pre ul ol li dl table caption figure figcaption])
    .uniq.freeze

  # page: the address of the page. base: what its relative addresses are
  # relative to, nearly always the same.
  def initialize(page:, base:)
    @page = page
    @base = base
    @doc = Nokogiri::XML::Document.new
  end

  # The body of the chapter, an element of an XML document. Each img in it has
  # the full web address of the picture to fetch.
  def call(html)
    body = @doc.create_element("div")
    flow(Nokogiri::HTML5.fragment(html, max_tree_depth: -1).children, body)
    left = MAX_PICTURES
    body.xpath(".//img").each { |img| self.class.without_picture(img) unless img["src"].present? && (left -= 1) >= 0 }
    tidy(body)
    body
  end

  private

  # Takes out what is empty, and ties the links inside the article to where
  # they lead.
  def tidy(body)
    body.xpath(".//*").reverse_each { |node| node.remove if node.name.in?(EMPTY_IS_NOTHING) && self.class.empty?(node) }
    tie_links(body)
  end

  # The ids of the page are kept only where a link leads, under a name that is
  # sure to be a valid one. A heading that links to itself, for whoever wants
  # its address, is only a heading.
  def tie_links(body)
    places = body.xpath(".//*[@id]").each_with_object({}) { |node, found| found[node["id"]] ||= node }
    names = {}
    body.xpath(".//a").each do |link|
      next unless link["href"].start_with?("#")

      place = places[link["href"].delete_prefix("#")]
      next link.replace(link.children) if place.nil? || link.ancestors.include?(place)

      link["href"] = "##{names[place] ||= "place#{names.size + 1}"}"
    end
    places.each_value { |node| names[node] ? node["id"] = names[node] : node.delete("id") }
    body.xpath(".//*[@id]").each { |node| node.delete("id") unless names[node] }
    body.xpath(".//span[not(@id)]").each { |node| node.replace(node.children) }
  end

  def add(parent, name) = parent.add_child(@doc.create_element(name))

  # Where paragraphs, lists and pictures may stand.
  def flow(nodes, parent)
    return inline(nodes, parent) if deep?(parent)

    nodes.each do |node|
      next text(node, parent) if node.text?
      next unless wanted?(node)

      case (name = node.name)
      when "img" then picture(node, parent)
      when "br", "hr" then add(parent, name)
      when "p" then blocks_in?(node) ? container(node, parent, "div") : inline(node.children, mark(node, add(parent, "p")))
      when "pre" then code_block(node, parent)
      when "ul", "ol" then list(node, parent)
      when "dl" then definitions(node, parent)
      when "table" then table(node, parent)
      when "figure" then figure(node, parent)
      when *HEADINGS.keys then inline(node.children, mark(node, add(parent, HEADINGS[name])))
      when *CONTAINERS.keys then container(node, parent, CONTAINERS[name])
      when *INLINE.keys then blocks_in?(node) ? flow(node.children, parent) : marked_text(node, parent)
      else flow(node.children, node["id"] ? mark(node, add(parent, "span")).parent : parent)
      end
    end
  end

  # Where only text and pictures may stand: a paragraph, a heading, a program.
  # A block in there gives its text, with a space after it, or in a program
  # (code: true) a new line. within: the elements of NOT_IN_ITSELF it is in.
  def inline(nodes, parent, within: [], code: false)
    deep = deep?(parent)
    nodes.each do |node|
      next text(node, parent) if node.text?
      next unless wanted?(node)

      case (name = node.name)
      when "img" then picture(node, parent)
      when "br" then code ? break_line(parent) : add(parent, "br")
      when *INLINE.keys
        next inline(node.children, parent, within: within, code: code) if deep || name.in?(within)

        marked_text(node, parent, within: within, code: code)
      else
        mark(node, add(parent, "span")) if node["id"]
        inline(node.children, parent, within: within, code: code)
        next unless name.in?(BLOCKS) || name == "tr"

        if !code then parent.add_child(@doc.create_text_node(" "))
        elsif !parent.text.end_with?("\n") then break_line(parent)
        end
      end
    end
  end

  def deep?(element) = element.ancestors.size > MAX_DEPTH
  def wanted?(node) = node.element? && LEFT_OUT.exclude?(node.name)
  def blocks_in?(node) = node.css(*BLOCKS).any?

  def text(node, parent)
    printable = self.class.printable(node.text)
    parent.add_child(@doc.create_text_node(printable)) unless printable.empty?
  end

  # The id of the page's element, for .tie_links.
  def mark(node, element)
    id = node["id"].presence || (node["name"].presence if node.name == "a")
    element["id"] = self.class.printable(id) if id
    element
  end

  def break_line(parent) = parent.add_child(@doc.create_text_node("\n"))
  def container(node, parent, name) = flow(node.children, mark(node, add(parent, name)))

  def marked_text(node, parent, within: [], code: false)
    return linked_text(node, parent, within: within, code: code) if node.name == "a"

    within += [ node.name ] if node.name.in?(NOT_IN_ITSELF)
    inline(node.children, mark(node, add(parent, INLINE[node.name])), within: within, code: code)
  end

  # A link around a picture alone would only be in the way of whoever taps the
  # picture to see it larger.
  def linked_text(node, parent, within:, code:)
    href = node.text.present? ? address(node["href"]) : nil
    element = mark(node, add(parent, href ? "a" : "span"))
    element["href"] = href if href
    within += [ "a" ] if href
    inline(node.children, element, within: within, code: code)
  end

  def address(href)
    href = href.to_s.strip
    return "##{fragment(href.delete_prefix("#"))}" if href.start_with?("#") && href.length > 1
    return href if href.match?(/\Amailto:[\w.+%-]+@[\w.-]+\z/)

    uri = Library::WebAddress.parse(href, base: @base) or return
    here = uri.fragment && uri.to_s.delete_suffix("##{uri.fragment}") == @page
    here ? "##{fragment(uri.fragment)}" : uri.to_s
  end

  def fragment(text) = self.class.printable(CGI.unescapeURIComponent(text).scrub)

  # Lines are often elements of their own, for their numbers or their colours.
  def code_block(node, parent)
    inline(node.children, mark(node, add(parent, "pre")), code: true)
  end

  # What stands between the items belongs to the one before it.
  def list(node, parent)
    list = mark(node, add(parent, node.name))
    list["start"] = node["start"] if node.name == "ol" && node["start"].to_s.match?(/\A-?\d{1,6}\z/)
    node.children.each do |child|
      next flow(child.children, mark(child, add(list, "li"))) if child.name == "li"
      next if child.text? ? child.text.blank? : !wanted?(child)

      flow([ child ], list.last_element_child || add(list, "li"))
    end
  end

  # Terms and what is said of them, in turn; when they are not, plain blocks.
  def definitions(node, parent)
    parts = node.xpath("dt | dd | div/dt | div/dd")
    return container(node, parent, "div") unless parts.map(&:name).join(" ").match?(/\A(?:(?:dt ?)+(?:dd ?)+)+\z/)

    list = mark(node, add(parent, "dl"))
    parts.each do |part|
      element = mark(part, add(list, part.name))
      part.name == "dt" ? inline(part.children, element) : flow(part.children, element)
    end
  end

  # A table of one column is there for its looks.
  def table(node, parent)
    rows = node.xpath("tr | thead/tr | tbody/tr | tfoot/tr").map { |row| [ row, row.xpath("th | td") ] }
      .reject { |_row, cells| cells.empty? }
    if rows.all? { |_row, cells| cells.one? }
      return rows.each { |_row, cells| container(cells.first, parent, "div") }
    end

    table = mark(node, add(parent, "table"))
    caption = node.at_xpath("caption")
    inline(caption.children, add(table, "caption")) if caption
    head, body = rows.partition { |row, _cells| row.parent.name == "thead" }
    # A table without a body is not a valid one.
    head, body = [], head if body.empty?
    { "thead" => head, "tbody" => body }.each do |name, group|
      next if group.empty?

      part = add(table, name)
      group.each { |row, cells| table_row(cells, mark(row, add(part, "tr"))) }
    end
  end

  def table_row(cells, row)
    cells.each do |cell|
      element = mark(cell, add(row, cell.name))
      %w[colspan rowspan].each { |span| element[span] = cell[span] if cell[span].to_s.match?(/\A[1-9]\d?\z/) }
      cell.name == "th" ? inline(cell.children, element) : flow(cell.children, element)
    end
  end

  def figure(node, parent)
    figure = mark(node, add(parent, "figure"))
    caption, rest = node.children.partition { |child| child.name == "figcaption" }
    flow(rest, figure)
    flow(caption.flat_map { |part| part.children.to_a }, add(figure, "figcaption")) if caption.any?
  end

  def picture(node, parent)
    element = add(parent, "img")
    element["src"] = picture_address(node).to_s
    element["alt"] = self.class.line(node["alt"]).to_s.truncate(500)
  end

  def picture_address(node)
    others = node.parent.name == "picture" ? node.parent.css("source") : []
    LATE_SETS.filter_map { |name| best_of(node[name]) }.first ||
      LATE_ADDRESSES.filter_map { |name| web_address(node[name]) }.first || web_address(node["src"]) ||
      others.filter_map { |source| best_of(source["data-srcset"] || source["srcset"]) }.first
  end

  def web_address(text) = (Library::WebAddress.parse(text, base: @base) if text.present?)

  # The smallest that is large enough, else the largest.
  def best_of(srcset)
    entries = srcset.to_s.scan(SRCSET_ENTRY).filter_map do |text, number, unit|
      uri = web_address(text) or next
      [ uri, unit == "w" ? number.to_f : (number || 1).to_f * WIDTH / 2 ]
    end
    entries.select { |_uri, width| width >= WIDTH }.min_by(&:last)&.first || entries.max_by(&:last)&.first
  end
end
