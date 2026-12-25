require_relative "../spec/support/epub_fixture"
require_relative "../spec/support/drm_fixture"

# A reflowable EPUB of the given chapters, each a list of paragraphs, for a
# book that is there in an old and a new version.
module NovelEpub
  module_function

  NUMBERS = %w[harbour lantern quarrel winter letter bridge orchard signal kitchen thunder ladder captain].freeze

  # Chapter +name+: paragraphs a screen holds only a few of, each with words no
  # other one has.
  def chapter(name, count = 12)
    Array.new(count) do |number|
      random = Random.new(name.sum * 100 + number)
      "#{name} #{number} begins. #{Array.new(90) { NUMBERS.sample(random: random) }.join(" ")}. So ended #{name} #{number}."
    end
  end

  def write(path, chapters)
    names = chapters.each_index.map { |index| "chapter#{index + 1}" }
    package = EpubFixture::CONTENT_OPF
      .sub(/<item .*?>/) { names.map { |name| "<item id=\"#{name}\" href=\"#{name}.xhtml\" media-type=\"application/xhtml+xml\"/>" }.join }
      .sub(/<itemref .*?>/) { names.map { |name| "<itemref idref=\"#{name}\"/>" }.join }
    pages = names.zip(chapters).map do |name, paragraphs|
      body = paragraphs.map { |text| "<p>#{text}</p>" }.join("\n")
      [ "OEBPS/#{name}.xhtml", EpubFixture::CHAPTER_XHTML.sub(%r{<body>.*</body>}m, "<body>#{body}</body>") ]
    end
    FileUtils.mkdir_p(File.dirname(path))
    File.binwrite(path, DrmFixture.zip([ *EpubFixture::ENTRIES.first(2), [ "OEBPS/content.opf", package ], *pages ]))
  end
end
