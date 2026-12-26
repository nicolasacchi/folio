require "rails_helper"

RSpec.describe Library::ArticlePictures do
  let(:site) { FakeSite.new }

  before { site.stub(self, "example.com" => [ FakeSite::PUBLIC ]) }
  after { site.close }

  def image(width, height, format = ".png", **options) = Vips::Image.black(width, height).write_to_buffer(format, **options)

  # The pictures of a body that shows those at +paths+, and that body.
  def fetch(*paths, fetcher: Library::Fetcher.new)
    images = paths.map { |path| %(<img src="http://example.com#{path}" alt="#{path}"/>) }.join
    @body = Nokogiri::XML("<div>#{images}</div>").root
    described_class.new(fetcher).call(@body)
  end

  it "leaves out what is too many pixels, too many bytes, or too small to be a picture" do
    site.answer("/vast", image(6000, 5000))
    site.answer("/dot", image(1, 1))
    site.answer("/line", image(300, 2))
    site.answer("/heavy", "\xFF\xD8\xFF".b + "x" * described_class::MAX_BYTES)
    site.answer("/good", image(300, 200))

    expect(fetch("/vast", "/dot", "/line", "/heavy", "/good").map(&:width)).to eq([ 300 ])
    expect(@body.text).to eq("[/vast][/dot][/line][/heavy]")
  end

  it "stops when they are too many bytes together" do
    picture = image(300, 200)
    stub_const("#{described_class}::MAX_TOTAL", picture.bytesize * 2 + 10)
    %w[/1 /2 /3 /4].each { |path| site.answer(path, picture) }

    expect(fetch("/1", "/2", "/3", "/4").size).to eq(2)
    expect(@body.text).to eq("[/3][/4]")
  end

  it "fetches a picture once, however often it is shown" do
    site.answer("/a", image(300, 200))

    expect(fetch("/a", "/a").size).to eq(1)
    expect(@body.xpath(".//img/@src").map(&:text)).to eq([ "images/1.png", "images/1.png" ])
    expect(site.requests).to eq([ "/a" ])
  end

  it "has the time that the page left, and no more" do
    site.answer("/slow") { |_socket| sleep }
    site.answer("/good", image(300, 200))
    started = Process.clock_gettime(Process::CLOCK_MONOTONIC)

    expect(fetch("/slow", "/good", fetcher: Library::Fetcher.new(deadline: 0.5))).to be_empty
    expect(Process.clock_gettime(Process::CLOCK_MONOTONIC) - started).to be < 5
    expect(site.requests).to eq([ "/slow" ])
  end

  it "puts a photo that lies on its side upright" do
    lying = Vips::Image.black(300, 200).mutate { |copy| copy.set_type!(GObject::GINT_TYPE, "orientation", 6) }
    site.answer("/photo", lying.write_to_buffer(".jpg"))

    expect(fetch("/photo").sole).to have_attributes(width: 200, height: 300)
  end

  it "makes a JPEG of what an EPUB may not have, on white where one could see through it" do
    clear = Vips::Image.black(300, 200, bands: 4).copy(interpretation: :srgb)
    site.answer("/a", clear.write_to_buffer(".webp"), type: "text/plain")

    picture = fetch("/a").sole
    expect(picture).to have_attributes(name: "1.jpg", type: "image/jpeg")
    expect(Vips::Image.new_from_buffer(picture.bytes, "").getpoint(10, 10)).to all(be > 250)
  end

  it "goes on after one that cannot be read" do
    site.answer("/broken", image(300, 200).byteslice(0, 60))
    site.answer("/odd", image(300, 200), type: "image/png; charset")

    expect(fetch("/broken", "/odd").size).to eq(1)
    expect(@body.text).to eq("[/broken]")
  end
end
