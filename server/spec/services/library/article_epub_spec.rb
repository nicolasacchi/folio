require "rails_helper"

RSpec.describe Library::ArticleEpub do
  let(:path) { File.join(@dir, "article.epub") }

  around { |example| Dir.mktmpdir { |dir| @dir = dir; example.run } }

  def picture(name, width, height)
    Library::ArticlePictures::Picture.new(name: name, type: "image/png", bytes: "", width: width, height: height)
  end

  def write(pictures: [], **about)
    article = Library::Article.new(
      url: "https://example.com/a?b=1&c=2", title: "Tides", byline: nil, site: "The Coast Letter", published_on: nil, language: "en",
      right_to_left: false, summary: nil, body: Nokogiri::XML("<div><p>The sea.</p></div>").root, **about
    )
    described_class.write(path, article, pictures)
    ZipReader.read(path).transform_values { |content| content.force_encoding("UTF-8") }
  end

  it "has the first picture for a cover that is large enough for one" do
    icon, wide, photo, larger = picture("1.png", 64, 64), picture("2.png", 900, 60), picture("3.png", 640, 480), picture("4.png", 1600, 1200)
    package = Nokogiri::XML(write(pictures: [ icon, wide, photo, larger ])["OEBPS/book.opf"]).remove_namespaces!

    expect(package.xpath("//item[@properties='cover-image']/@href").map(&:text)).to eq([ "images/3.png" ])
    expect(package.at_xpath("//meta[@name='cover']/@content").text).to eq(package.at_xpath("//item[@href='images/3.png']/@id").text)
    expect(write(pictures: [ icon ])["OEBPS/book.opf"]).not_to include("cover")
  end

  it "takes a title for what it is, whatever is in it" do
    title = %q(CONTENT is "king" & \\0 <b> #{x})
    chapter = Nokogiri::XML(write(title: title)["OEBPS/article.xhtml"], &:strict).remove_namespaces!

    expect(chapter.xpath("//title | //h1").map(&:text)).to eq([ title, title ])
    expect(chapter.at_xpath("//section/p[2]").text).to eq("The sea.")
  end
end
