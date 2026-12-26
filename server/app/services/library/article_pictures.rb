# Fetches the pictures of an article and makes them ones a Kindle can show.
# The pictures are extra: one that cannot be had leaves its description in
# square brackets, and the article does without it.
class Library::ArticlePictures
  MAX_BYTES = 10.megabytes
  MAX_TOTAL = 40.megabytes
  # More than any Kindle draws.
  WIDTH = 1600
  HEIGHT = 2400
  # A small file can unfold to a picture that fills the memory.
  MAX_PIXELS = 25_000_000
  # Smaller ones are there to count the readers, or to fill a gap.
  MIN_SIDE = 8

  # What the file is, by its first bytes: the site may say anything. Those in
  # KEPT are fine for an EPUB as they are.
  SIGNATURES = {
    jpeg: /\A\xFF\xD8\xFF/n, png: /\A\x89PNG\r\n\x1A\n/n, gif: /\AGIF8/n, webp: /\ARIFF.{4}WEBP/mn,
    avif: /\A.{4}ftyp(?:avif|avis|mif1)/mn
  }.freeze
  KEPT = { jpeg: "jpg", png: "png", gif: "gif" }.freeze

  # name: the file name in the book.
  Picture = Data.define(:name, :type, :bytes, :width, :height)

  def initialize(fetcher)
    @fetcher = fetcher
    @pictures = {}
    @total = 0
  end

  # Changes the img elements in +body+ and returns the Pictures they show, in
  # that order, each once.
  def call(body)
    body.xpath(".//img").each do |img|
      picture = @pictures.fetch(img["src"]) { |url| @pictures[url] = fetch(url) }
      picture ? img["src"] = "images/#{picture.name}" : Library::ArticleMarkup.without_picture(img)
    end
    @pictures.values.compact
  end

  private

  def fetch(url)
    return if @total >= MAX_TOTAL

    bytes = @fetcher.get(url, limit: [ MAX_BYTES, MAX_TOTAL - @total ].min).body
    @total += bytes.bytesize
    prepare(bytes)
  rescue StandardError => error
    Rails.logger.info("[web_article] no picture from #{url}: #{error.message.lines.first&.strip}")
    nil
  end

  def prepare(bytes)
    format, = SIGNATURES.find { |_name, signature| signature.match?(bytes) }
    return unless format

    # Only the header so far.
    image = Vips::Image.new_from_buffer(bytes, "")
    width, height = image.width, image.height
    return if [ width, height ].min < MIN_SIDE || width * height > MAX_PIXELS

    unless KEPT[format] && width <= WIDTH && height <= HEIGHT && upright?(image)
      image = Vips::Image.thumbnail_buffer(bytes, WIDTH, height: HEIGHT, size: :down)
      format = :jpeg unless format == :png
      bytes = format == :png ? image.pngsave_buffer(strip: true) : jpeg(image)
    end
    Picture.new(name: "#{@pictures.size + 1}.#{KEPT[format]}", type: "image/#{format}", bytes: bytes,
                width: image.width, height: image.height)
  end

  # A photo can lie on its side and say so in its header, which not every
  # reader looks at.
  def upright?(image) = image.get_typeof("orientation").zero? || image.get("orientation") <= 1

  def jpeg(image)
    image = image.flatten(background: 255) if image.has_alpha?
    image.jpegsave_buffer(Q: 85, strip: true)
  end
end
