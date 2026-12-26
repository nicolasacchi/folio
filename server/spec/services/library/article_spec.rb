require "rails_helper"

RSpec.describe Library::Article do
  let(:url) { "https://coast.example.com/2026/lighthouse/week.html" }
  let(:filler) { "<p>#{"The sea was calm, and the lamp turned as it does every night of the year. " * 4}</p>" * 4 }

  def page(html, charset: nil) = Library::Fetcher::Response.new(url: url, type: "text/html", charset: charset, body: html.b)

  # Here instead of in a process of its own, which takes its time to start.
  before do |example|
    next if example.metadata[:own_process]

    allow(Library::ArticleProcess).to receive(:call) do |page|
      found = Library::ArticleExtraction.new(url: page.url, charset: page.charset, body: page.body).call
      JSON.parse(found.to_json)
    end
  end

  def extract(html, **options) = described_class.extract(page(html, **options))

  # The body as text of XHTML.
  def body(html)
    article = extract("<html><head><title>A Week at the Lighthouse</title></head><body><article>#{filler}#{html}#{filler}</article></body></html>")
    Library::ArticleMarkup.xml(article.body)
  end

  describe "a rich article" do
    let(:article) { extract(file_fixture("web_article.html").read) }

    it "says what the article is, without the name of the site in the title or a By before the author" do
      expect(article).to have_attributes(
        title: "A Week at the Lighthouse", byline: "Serena Bianchi", author: "Serena Bianchi", site: "The Coast Letter",
        published_on: Date.new(2026, 5, 3), language: "en", summary: "Seven days with a lamp, a ladder & the sea."
      )
    end

    it "keeps the text and leaves out what stands around it" do
      text = article.body.text

      expect(text).to include("On the first morning", "How the lamp works", "He told it again on Friday")
      [ "Shop", "Log in", "Ten beaches", "Privacy", "Subscribe", "tracker", "color: red" ].each do |other|
        expect(text).not_to include(other)
      end
      expect(article.body.xpath(".//@*").map(&:name).uniq - %w[href src alt id colspan]).to be_empty
    end

    it "gives links and pictures their full address, also a picture that the page loads late" do
      expect(article.body.css("img").map { |img| img["src"] }).to eq([
        "https://coast.example.com/2026/lighthouse/pictures/lamp.png?size=large&v=2", "https://coast.example.com/late/stairs.jpg"
      ])
      expect(article.body.css("a").map { |a| a["href"] }).to include("https://coast.example.com/2026/places/cape.html")
    end

    it "keeps programs line by line, tables, and the way to a note and back" do
      expect(article.body.at_css("pre").text).to eq(%(if dark?\n  lamp.turn(seconds: 10) && log << "on"\nend))
      expect(article.body.css("table tr").map { |row| row.css("th, td").map(&:text) })
        .to eq([ %w[Day Sight Visitors], [ "Monday", "12 miles", "Elmer, Egon" ], [ "Tuesday", "Fog all day" ] ])
      note = article.body.at_css("sup a")
      expect(article.body.at_css(note["href"]).text).to include("two sledges")
      expect(article.body.at_css("h2").to_xml).to eq("<h2>How the lamp works</h2>")
    end
  end

  it "has the site for an author when nobody is named" do
    article = extract("<title>Tides</title>#{filler}")

    expect(article).to have_attributes(author: "coast.example.com", byline: nil, published_on: nil, language: "und")
  end

  it "reads a page in the character set it is in, whatever is said of it" do
    text = "<title>Caffè</title>#{filler}<p>Perché il caffè costa 2 €.</p>"

    [ extract(text, charset: "iso-8859-1"), extract(text.encode("Windows-1252"), charset: "ISO-8859-1"),
      extract(text.encode("Windows-1252")), extract(%(<meta charset="iso-8859-15">#{text}).encode("ISO-8859-15")) ].each do |article|
      expect(article.title).to eq("Caffè")
      expect(article.body.text).to include("Perché il caffè costa 2 €.")
    end
  end

  describe "pictures the page offers in several ways" do
    def source(html) = body("<figure>#{html}</figure>")[/src="([^"]*)"/, 1]

    it "takes one that is large enough, not the largest" do
      set = "https://img.example.com/w_400,c_limit/a.jpg 400w, https://img.example.com/w_1300,c_limit/a.jpg 1300w, /a-4000.jpg 4000w"

      expect(source(%(<img src="/a.jpg" srcset="#{set}">))).to eq("https://img.example.com/w_1300,c_limit/a.jpg")
      expect(source(%(<img src="/a.jpg" srcset="/a.jpg, /a2.jpg 2x">))).to eq("https://coast.example.com/a2.jpg")
    end

    it "finds the one of a picture element, and the one for browsers without JavaScript" do
      expect(source(%(<picture><source srcset="/b.webp"><img src="data:image/gif;base64,R0lGODlhAQAB" alt="b"></picture>))).to eq("https://coast.example.com/b.webp")
      expect(source(%(<img src="data:image/gif;base64,R0lGODlhAQAB"><noscript><img src="/c.jpg"></noscript>)))
        .to eq("https://coast.example.com/c.jpg")
    end
  end

  it "makes valid markup of markup that is not" do
    expect(body(%(<ul>One<li>Two</li><ul><li>Three</li></ul></ul>))).to include("<ul><li>One</li><li>Two<ul><li>Three</li></ul></li></ul>")
    expect(body(%(<b><p>Bold</p></b>))).to include("<p>Bold</p>").and(satisfy { |xml| !xml.include?("<b>") })
    expect(body(%(<h3><div>A</div><div>B</div></h3><p>x\u0001y</p>))).to include("<h3>A B </h3>", "<p>xy</p>")
    expect(body(%(<dl><dt>Term</dt><dd>Said</dd><div><dt>Other</dt><dd>Said too</dd></div></dl>)))
      .to include("<dl><dt>Term</dt><dd>Said</dd><dt>Other</dt><dd>Said too</dd></dl>")
    expect(body(%(<table><tr><td>1</td><th><h4>One</h4></th></tr><tr><td>2</td><td>Two</td></tr></table>)))
      .to include("<table><tbody><tr><td>1</td><th>One </th></tr><tr><td>2</td><td>Two</td></tr></tbody></table>")
    expect(body(%(<dl><dd>Said first</dd><dt>Term</dt></dl>))).to include("<div><div>Said first</div><div>Term</div></div>")
    expect(body(%(<p>A <dfn>lamp <i>is <dfn>a light</dfn></i></dfn>.</p>))).to include("<p>A <dfn>lamp <i>is a light</i></dfn>.</p>")
    expect(body(%(<p><a href="#nowhere">Up</a> <a href="javascript:alert(1)">Run</a> <a href="ht!tp:x y">Odd</a></p>)))
      .to match(%r{<p>Up Run (Odd|<a href="[^"<> ]+">Odd</a>)</p>})
  end

  it "keeps the first pictures of a page that has too many, and the description of the others" do
    stub_const("Library::ArticleMarkup::MAX_PICTURES", 2)
    pictures = (1..4).map { |number| %(<p><img src="/#{number}.jpg" alt="Picture #{number}"></p>) }.join

    expect(body(pictures)).to include(%(<p><img src="https://coast.example.com/2.jpg" alt="Picture 2"/></p><p>[Picture 3]</p>))
  end

  it "takes out a picture that cannot be had with what is empty without it, but not the place a link leads to" do
    article = extract("<title>Tides</title><article>#{filler}<p>See <a href='#map'>the map</a>.</p><figure><p><img src='/a.jpg'></p></figure>" \
                      "<figure id='map'><img src='/b.jpg'></figure>#{filler}</article>")
    article.body.xpath(".//img").each { |img| Library::ArticleMarkup.without_picture(img) }

    expect(article.body.xpath(".//figure").map { |figure| "##{figure["id"]}" }).to eq([ article.body.at_css("a")["href"] ])
  end

  it "is not found where there is hardly any text, a login, or nothing at all" do
    login = "<h1>Welcome back</h1><p>Please log in to go on reading.</p><form><input name=user><input type=password name=pass><button>Log in</button></form>"

    [ "<p>Only a line.</p>", login, "" ].each do |html|
      expect { extract(html) }.to raise_error(described_class::Missing, "No article found on that page. It may need a login or a browser.")
    end
  end

  describe "the process of its own", :own_process do
    def too_complicated = raise_error(described_class::Missing, "That page is too complicated to make a book of.")

    def memory = File.read("/proc/self/status")[/VmHWM:\s+(\d+) kB/, 1].to_i.kilobytes

    def gone?(pid)
      File.read("/proc/#{pid}/stat").match?(/\) Z /)
    rescue Errno::ENOENT
      true
    end

    it "finds the same article" do
      expect(extract(file_fixture("web_article.html").read)).to have_attributes(
        title: "A Week at the Lighthouse", published_on: Date.new(2026, 5, 3), language: "en", right_to_left: false
      )
      expect { extract("<p>Only a line.</p>") }.to raise_error(described_class::Missing, /No article found/)
    end

    # Calibre leaves out what is nested deeper than some 250 levels, and all
    # that comes after it.
    it "keeps all the text of an article nested deeper than a Kindle copy can be" do
      { "<blockquote>" => "</blockquote>", "<b><i>" => "</i></b>", "<ul><li>" => "</li></ul>" }.each do |open, close|
        article = extract("<title>Tides</title><article>#{filler}#{open * 300}<p>The <em>innermost</em> words.</p>#{close * 300}#{filler}" \
                          "<p>The last words of it all, after everything else.</p></article>")

        expect(article.body.text).to include("The innermost words.").and end_with("after everything else.")
        expect(article.body.xpath(".//*").map { |node| node.ancestors.size }.max).to be < 120
      end
    end

    it "takes a page that fills the memory down with it, and nothing else" do
      trap = "<p>#{(1..900).map { |number| "<b id=#{number}>" }.join}#{"<p>x" * 4000}"
      before = memory

      expect { extract(trap) }.to too_complicated
      expect(memory - before).to be < 100.megabytes
    end

    it "is refused for a page nested too deep" do
      expect { extract("<div>" * 5000 + filler) }.to too_complicated
    end

    it "is stopped when it takes too long, on the processor or only by the clock" do
      Dir.mktmpdir do |dir|
        stub_const("Library::ArticleProcess::PROGRAM", File.join(dir, "program.rb"))
        stub_const("Library::ArticleProcess::LIMITS", Library::ArticleProcess::LIMITS.merge(rlimit_cpu: 1))
        File.write(Library::ArticleProcess::PROGRAM, "loop {}")
        expect { extract(filler) }.to too_complicated

        stub_const("Library::ArticleProcess::TIME_LIMIT", 3)
        pids = File.join(dir, "pids")
        File.write(Library::ArticleProcess::PROGRAM, "File.write(#{pids.inspect}, [ $$, spawn('sleep', '60') ].join(' ')); sleep")
        expect { extract(filler) }.to too_complicated
        # With all it had started.
        Timeout.timeout(5) { sleep 0.01 until File.read(pids).split.all? { |pid| gone?(pid) } }
      end
    end

    it "is refused when it answers anything else than an article" do
      Dir.mktmpdir do |dir|
        stub_const("Library::ArticleProcess::PROGRAM", File.join(dir, "answer.rb"))
        [ "", "puts 'hello'", %(puts '{"body": "<div><p></div>"}'), "exit 3" ].each do |code|
          File.write(Library::ArticleProcess::PROGRAM, code)
          expect { extract(filler) }.to too_complicated
        end
      end
    end
  end
end
