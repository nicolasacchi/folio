# The EPUB of an article (Library::Article): an EPUB 3 of one chapter, with the
# table of contents twice, as EPUB 3 wants it (nav) and as older readers do
# (ncx). The body has its pictures by now (Library::ArticlePictures).
class Library::ArticleEpub
  # The smallest picture that makes a cover.
  COVER = [ 300, 200 ].freeze

  CONTAINER = <<~XML.freeze
    <?xml version="1.0" encoding="utf-8"?>
    <container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
    <rootfiles>
    <rootfile full-path="OEBPS/book.opf" media-type="application/oebps-package+xml"/>
    </rootfiles>
    </container>
  XML

  STYLE = <<~CSS.freeze
    h1 { font-size: 1.5em; line-height: 1.2; margin: 1em 0 .3em; text-align: left; }
    h2, h3, h4, h5, h6 { line-height: 1.2; margin: 1.4em 0 .4em; text-align: left; page-break-after: avoid; }
    p { margin: 0 0 .8em; }
    .about { font-size: .85em; margin-bottom: 1.8em; }
    .source { font-size: .85em; margin-top: 1em; word-wrap: break-word; }
    blockquote { margin: 1em 1.5em; }
    img { max-width: 100%; height: auto; }
    figure { margin: 1.2em 0; page-break-inside: avoid; }
    figcaption { font-size: .85em; margin-top: .3em; }
    pre { font-family: monospace; font-size: .8em; white-space: pre-wrap; word-wrap: break-word; margin: 1em 0; }
    code, kbd, samp { font-family: monospace; }
    table { border-collapse: collapse; margin: 1em 0; font-size: .85em; }
    th, td { border: 1px solid #888; padding: .3em .5em; text-align: left; vertical-align: top; }
    caption { font-size: .9em; padding-bottom: .4em; }
    dd { margin: 0 0 .5em 1.5em; }
  CSS

  def self.write(path, article, pictures) = new(article, pictures).write(path)

  def initialize(article, pictures)
    @article = article
    @pictures = pictures
  end

  def write(path)
    # Readers look for the mimetype at a fixed place, as it is.
    Library::Zip.write(path, [
      [ "mimetype", "application/epub+zip", :stored ],
      [ "META-INF/container.xml", CONTAINER, :deflated ],
      [ "OEBPS/book.opf", package, :deflated ],
      [ "OEBPS/nav.xhtml", navigation, :deflated ],
      [ "OEBPS/toc.ncx", ncx, :deflated ],
      [ "OEBPS/style.css", STYLE, :deflated ],
      [ "OEBPS/article.xhtml", chapter, :deflated ],
      *@pictures.map { |picture| [ "OEBPS/images/#{picture.name}", picture.bytes, :stored ] }
    ])
  end

  private

  def h(text) = ERB::Util.html_escape(text)

  def title = h(@article.title)
  def language = h(@article.language)
  # The same page is the same book, wherever it is made.
  def identifier = "urn:uuid:#{Digest::UUID.uuid_v5(Digest::UUID::URL_NAMESPACE, @article.url)}"

  def package
    cover = @pictures.find { |picture| picture.width >= COVER[0] && picture.height >= COVER[1] }
    items = @pictures.map do |picture|
      %(<item id="#{item_id(picture)}" href="images/#{picture.name}" media-type="#{picture.type}"#{' properties="cover-image"' if picture == cover}/>)
    end
    details = [
      ("<dc:date>#{@article.published_on.iso8601}</dc:date>" if @article.published_on),
      ("<dc:description>#{h(@article.summary)}</dc:description>" if @article.summary),
      (%(<meta name="cover" content="#{item_id(cover)}"/>) if cover)
    ]
    <<~XML
      <?xml version="1.0" encoding="utf-8"?>
      <package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="book_id" xml:lang="#{language}">
      <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
      <dc:identifier id="book_id">#{identifier}</dc:identifier>
      <dc:title>#{title}</dc:title>
      <dc:creator id="author">#{h(@article.author)}</dc:creator>
      <meta refines="#author" property="role" scheme="marc:relators">aut</meta>
      <dc:language>#{language}</dc:language>
      <dc:publisher>#{h(@article.site)}</dc:publisher>
      <dc:source>#{h(@article.url)}</dc:source>
      <meta property="dcterms:modified">#{Time.now.utc.strftime("%Y-%m-%dT%H:%M:%SZ")}</meta>
      #{details.compact.join("\n")}
      </metadata>
      <manifest>
      <item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>
      <item id="ncx" href="toc.ncx" media-type="application/x-dtbncx+xml"/>
      <item id="style" href="style.css" media-type="text/css"/>
      <item id="article" href="article.xhtml" media-type="application/xhtml+xml"/>
      #{items.join("\n")}
      </manifest>
      <spine toc="ncx"#{' page-progression-direction="rtl"' if @article.right_to_left}>
      <itemref idref="article"/>
      </spine>
      </package>
    XML
  end

  def item_id(picture) = "picture_#{picture.name.tr(".", "_")}"

  def navigation
    page(%(<nav epub:type="toc" id="toc">\n<ol>\n<li><a href="article.xhtml">#{title}</a></li>\n</ol>\n</nav>))
  end

  def ncx
    <<~XML
      <?xml version="1.0" encoding="utf-8"?>
      <ncx xmlns="http://www.daisy.org/z3986/2005/ncx/" version="2005-1" xml:lang="#{language}">
      <head>
      <meta name="dtb:uid" content="#{identifier}"/>
      <meta name="dtb:depth" content="1"/>
      <meta name="dtb:totalPageCount" content="0"/>
      <meta name="dtb:maxPageNumber" content="0"/>
      </head>
      <docTitle><text>#{title}</text></docTitle>
      <navMap>
      <navPoint id="article" playOrder="1"><navLabel><text>#{title}</text></navLabel><content src="article.xhtml"/></navPoint>
      </navMap>
      </ncx>
    XML
  end

  def chapter
    about = [ @article.byline, @article.site, @article.published_on&.iso8601 ].compact.uniq.join(" · ")
    url = h(@article.url)
    page(<<~XML)
      <section epub:type="chapter">
      <h1>#{title}</h1>
      <p class="about">#{h(about)}</p>
      #{@article.body.children.map { |node| Library::ArticleMarkup.xml(node) }.join}
      <hr/>
      <p class="source">#{h(@article.site)}: <a href="#{url}">#{url}</a></p>
      </section>
    XML
  end

  def page(content)
    direction = ' dir="rtl"' if @article.right_to_left
    <<~XML
      <?xml version="1.0" encoding="utf-8"?>
      <!DOCTYPE html>
      <html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops" lang="#{language}" xml:lang="#{language}"#{direction}>
      <head>
      <meta charset="utf-8"/>
      <title>#{title}</title>
      <link rel="stylesheet" type="text/css" href="style.css"/>
      </head>
      <body>
      #{content}
      </body>
      </html>
    XML
  end
end
