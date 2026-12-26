# Finds the article in the HTML of a page. This is the part that reads what a
# stranger wrote, so it runs in a process of its own with little to spend:
# script/extract_article.rb loads this file, Library::ArticleMarkup and
# Library::WebAddress without Rails, which is why these three use nothing of it
# but a few extensions of Active Support.
class Library::ArticleExtraction
  MIN_WORDS = 150
  # Scripts without spaces between the words: each sign counts.
  WORD = /[\p{Han}\p{Hiragana}\p{Katakana}\p{Thai}]|[\p{Alnum}'’]+/
  MAX_DEPTH = 1000
  # What Folio still has to hold and to go through afterwards. Long
  # articles of Wikipedia have less than a tenth of that.
  MAX_NODES = 200_000
  # What a site itself leaves out on paper.
  NOT_PRINTED = ".noprint, .no-print, .d-print-none, .mw-editsection".freeze
  LANGUAGE = /\A[a-z]{2,3}(-[a-z0-9]{2,8})*\z/i

  # url: where the page is. charset: what the site says of it, or nil. body: the
  # bytes.
  def initialize(url:, charset:, body:)
    @url = url
    @charset = charset
    @body = body
  end

  # What Library::Article is made of, as JSON can carry it, or nil when there is
  # no article. body: XHTML in one div.
  def call
    @doc = Nokogiri::HTML5(html, max_tree_depth: MAX_DEPTH)
    @doc.css(NOT_PRINTED).remove
    found = Readability::Document.new(@doc, url: @url).parse or return
    body = Library::ArticleMarkup.new(page: @url, base: base).call(found.content)
    raise "more than #{MAX_NODES} nodes" if body.xpath("count(.//node())") > MAX_NODES
    return if body.text.scan(WORD).size < MIN_WORDS

    { url: @url, title: title(found), byline: byline(found), site: site(found), published_on: published_on(found)&.iso8601,
      language: language(found), right_to_left: found.dir == "rtl", summary: line(found.excerpt)&.truncate(1000),
      body: Library::ArticleMarkup.xml(body) }
  end

  private

  def line(text) = Library::ArticleMarkup.line(text)
  def meta(name) = line(@doc.at_css(%(meta[property="#{name}"], meta[name="#{name}"], meta[itemprop="#{name}"]))&.[]("content"))

  # UTF-8 when it can be, whatever the page says; else what it says, else what
  # browsers take for granted.
  def html
    text = @body.dup.force_encoding(Encoding::UTF_8)
    return text.delete_prefix("\uFEFF") if text.valid_encoding?

    name = @charset || @body.byteslice(0, 1024)[/<meta[^>]+charset=["']?([\w-]+)/i, 1]
    encoding = encoding_named(name)
    return text.scrub if encoding == Encoding::UTF_8

    @body.encode(Encoding::UTF_8, encoding, invalid: :replace, undef: :replace)
  rescue Encoding::ConverterNotFoundError
    text.scrub
  end

  def encoding_named(name)
    encoding = Encoding.find(name.to_s)
    encoding == Encoding::ISO_8859_1 ? Encoding::Windows_1252 : encoding
  rescue ArgumentError
    Encoding::Windows_1252
  end

  def base
    declared = @doc.at_css("base[href]")
    (declared && Library::WebAddress.parse(declared["href"], base: @url) || @url).to_s
  end

  # Many pages add the name of the site to their title, but not to the
  # heading: "A Day by the Sea | The Example".
  def title(found)
    title = line(found.title) || host
    heading = @doc.css("h1, h2").filter_map { |node| line(node.text) }.find do |text|
      title.start_with?(text) && title.delete_prefix(text).match?(/\A\s*[|–—:·-]\s/)
    end
    (heading || title).truncate(250)
  end

  # "By Serena Bianchi · 3 May 2026", "di Serena Bianchi"
  def byline(found)
    names = line(found.byline).to_s.split(/\s+[·|•]\s+/).reject { |part| part.match?(/\d|\Aabout\b|:\/\//i) }
    names.first&.sub(/\A(?:[Bb]y:?|BY|di|von|par|por)\s+/, "").presence&.truncate(120)
  end

  def site(found) = (meta("og:site_name") || line(found.site_name) || host).truncate(120)
  def host = URI.parse(@url).hostname.delete_prefix("www.")

  def published_on(found)
    said = line(found.published_time) || meta("datePublished") || meta("date") ||
      @doc.at_css("time[itemprop=datePublished][datetime], article time[datetime]")&.[]("datetime")
    Date.parse(said) if said
  rescue ArgumentError # also one far too long to be a date
    nil
  end

  def language(found)
    [ found.lang, meta("og:locale") ].compact.map { |tag| tag.strip.tr("_", "-") }.grep(LANGUAGE).first || "und"
  end
end
