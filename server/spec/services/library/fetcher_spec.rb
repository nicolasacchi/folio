require "rails_helper"

RSpec.describe Library::Fetcher do
  let(:site) { FakeSite.new }

  before { site.stub(self, "example.com" => [ FakeSite::PUBLIC ], "www.example.com" => [ FakeSite::PUBLIC ]) }
  after { site.close }

  def get(url, limit: 1.kilobyte, types: nil, **options)
    described_class.new(**options).get(url, limit: limit, types: types)
  end

  def refuse(message) = raise_error(described_class::Error, message)

  it "gives the page, what the site says of it, and where it was in the end" do
    site.redirect("/old", to: "http://www.example.com/a/b?x=1#part")
    site.redirect("/a/b?x=1", to: "../c%20d/caffè?a[]=1")
    site.answer("/c%20d/caff%C3%A8?a%5B%5D=1", "<p>Ciao</p>", type: "Text/HTML; charset=ISO-8859-1")

    expect(get("http://example.com/old")).to have_attributes(
      body: "<p>Ciao</p>", type: "text/html", charset: "ISO-8859-1", url: "http://www.example.com/c%20d/caff%C3%A8?a%5B%5D=1"
    )
  end

  describe "where it does not go" do
    it "refuses every address that is not public, however it is written" do
      %w[http://127.0.0.1/ http://10.1.2.3/ http://192.168.1.37/ http://169.254.169.254/latest/meta-data/ http://100.64.0.1/
         http://0.0.0.0/ http://[::1]/ http://[::]/ http://[fe80::1]/ http://[fd00::1]/ http://[::ffff:192.168.1.37]/
         http://[64:ff9b::c0a8:125]/ http://[2002:c0a8:125::1]/].each do |url|
        expect { get(url) }.to raise_error(described_class::Refused), url
      end
      expect(site.connections).to be_empty
    end

    it "refuses a name that leads into the home network, even if only one of its addresses does" do
      site.stub(self, "router.example.com" => [ "192.168.1.1" ], "both.example.com" => [ FakeSite::PUBLIC, "10.0.0.5" ])

      expect { get("http://router.example.com/") }.to raise_error(described_class::Refused)
      expect { get("http://both.example.com/") }.to raise_error(described_class::Refused)
      expect(site.connections).to be_empty
    end

    it "refuses a redirect to a private address" do
      site.redirect("/", to: "http://169.254.169.254/latest/meta-data/")

      expect { get("http://example.com/") }.to raise_error(described_class::Refused)
      expect(site.connections).to eq([ [ FakeSite::PUBLIC, 80 ] ])
    end

    it "connects to the address it checked, when the name has another one a moment later" do
      answers = [ [ FakeSite::PUBLIC ] ]
      site.stub(self) { answers.shift || [ "127.0.0.1" ] }
      site.answer("/", "hello")
      site.redirect("/again", to: "/")

      expect(get("http://example.com/").body).to eq("hello")
      expect(site.connections).to eq([ [ FakeSite::PUBLIC, 80 ] ])

      answers << [ FakeSite::PUBLIC ]
      expect { get("http://example.com/again") }.to raise_error(described_class::Refused)
      expect(site.connections.map(&:first).uniq).to eq([ FakeSite::PUBLIC ])
    end

    it "refuses other ports and other kinds of address" do
      %w[http://example.com:8080/ https://example.com:22/ ftp://example.com/ file:///etc/passwd javascript:alert(1) nonsense].each do |url|
        expect { get(url) }.to raise_error(described_class::Refused), url
      end
      expect(site.connections).to be_empty
    end
  end

  describe "https" do
    let(:authority) { FakeSite::Authority.new }
    let(:site) { FakeSite.new(certificate: authority.issue("example.com")) }

    def trust(authority)
      store = OpenSSL::X509::Store.new.tap { |known| known.add_cert(authority.certificate) }
      stub_const("OpenSSL::SSL::SSLContext::DEFAULT_CERT_STORE", store)
    end

    before { site.answer("/", "hello") }

    it "fetches from a site that proves its name" do
      trust(authority)

      expect(get("https://example.com/")).to have_attributes(body: "hello", url: "https://example.com/")
      expect(site.connections).to eq([ [ FakeSite::PUBLIC, 443 ] ])
    end

    it "takes nothing from one that proves another name, or that nobody known vouches for" do
      trust(authority)
      expect { get("https://www.example.com/") }.to refuse(/No secure connection/)

      trust(FakeSite::Authority.new)
      expect { get("https://example.com/") }.to refuse(/No secure connection/)
      expect(site.requests).to be_empty
    end
  end

  it "refuses the public addresses of its own network" do
    allow(Socket).to receive(:ip_address_list).and_return(
      [ Addrinfo.ip("2a02:1210:5:7::20"), Addrinfo.ip("fe80::1"), Addrinfo.ip("85.4.3.2"), Addrinfo.ip("127.0.0.1") ]
    )
    site.answer("/", "hello")

    %w[http://[2a02:1210:5:7::1]/ http://85.4.3.2/].each { |url| expect { get(url) }.to raise_error(described_class::Refused), url }
    %w[http://[2a02:1210:5:8::1]/ http://85.4.3.3/].each { |url| expect(get(url).body).to eq("hello") }
  end

  it "tries the next address of a site when one does not answer" do
    site.stub(self, "example.com" => [ "2606:2800:21f::1", "93.184.216.35", FakeSite::PUBLIC ])
    site.silent = "93.184.216.35"
    site.answer("/", "hello")

    expect(get("http://example.com/").body).to eq("hello")
    expect(site.connections.map(&:first)).to eq([ "93.184.216.35", FakeSite::PUBLIC ])
  end

  describe "how much and how long" do
    it "refuses a body that is said to be larger than the limit" do
      site.answer("/", "x" * 2000)

      expect { get("http://example.com/") }.to refuse("It is larger than 1 KB.")
    end

    it "stops reading a body without an end" do
      site.answer("/") do |socket|
        socket << "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n"
        loop { socket << "x" * 1000 }
      end

      expect { get("http://example.com/", limit: 100.kilobytes) }.to refuse("It is larger than 100 KB.")
    end

    it "counts a packed body as large as it unpacks" do
      site.answer("/", Zlib.gzip("x" * 900), headers: { "Content-Encoding" => "gzip" })
      site.answer("/bomb", Zlib.gzip("x" * 1_000_000), headers: { "Content-Encoding" => "gzip" })

      expect(get("http://example.com/").body).to eq("x" * 900)
      expect { get("http://example.com/bomb") }.to refuse("It is larger than 1 KB.")
    end

    it "stops reading a head without an end, in one line or in many" do
      { "/line" => "x" * 1000, "/lines" => "X-More: #{"x" * 500}\r\n" }.each do |path, more|
        sent = 0
        site.answer(path) do |socket|
          socket << "HTTP/1.1 200 OK\r\nX-First: "
          loop { socket << more; sent += more.bytesize }
        end

        expect { get("http://example.com#{path}") }.to refuse("The connection to the site failed.")
        # What the sockets hold comes on top of what was read.
        expect(sent).to be < 20.megabytes
      end
    end

    it "stops reading a line without an end between the pieces of a body" do
      site.answer("/") do |socket|
        socket << "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\na\r\n1;"
        loop { socket << "x" * 1000 }
      end

      expect { get("http://example.com/") }.to refuse("The connection to the site failed.")
    end

    it "reads a large body in pieces, after a long but honest head" do
      piece = "x" * 40_000
      site.answer("/") do |socket|
        socket << "HTTP/1.1 200 OK\r\nX-Long: #{"x" * 30_000}\r\nTransfer-Encoding: chunked\r\n\r\n"
        10.times { socket << "#{piece.bytesize.to_s(16)}\r\n#{piece}\r\n" }
        socket << "0\r\n\r\n"
      end

      expect(get("http://example.com/", limit: 1.megabyte).body.bytesize).to eq(400_000)
    end

    it "gives up at its deadline, also on a site that never stops sending a little" do
      site.answer("/") do |socket|
        socket << "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n"
        loop { socket << "x"; sleep 0.02 }
      end
      fetcher = described_class.new(deadline: 0.3)

      expect { fetcher.get("http://example.com/", limit: 1.megabyte) }.to refuse("The site took too long to answer.")
      # One deadline for all it is asked for.
      expect { fetcher.get("http://example.com/", limit: 1.megabyte) }.to refuse("The site took too long to answer.")
      expect(site.requests).to eq([ "/" ])
    end

    it "does not follow redirects without end" do
      site.redirect("/", to: "/")

      expect { get("http://example.com/") }.to refuse(/without end/)
    end
  end

  it "reads what sites write as the content type, and knows a name that cannot be one" do
    { "text/html; charset: utf-8" => nil, "text/html; charset" => nil, %(text/html; charset="utf-8") => "utf-8",
      "text/html;charset=Windows-1252;x" => "Windows-1252" }.each_with_index do |(type, charset), index|
      site.answer("/#{index}", "hello", type: type)
      expect(get("http://example.com/#{index}", types: %w[text/html])).to have_attributes(type: "text/html", charset: charset)
    end

    allow(Resolv).to receive(:getaddresses).and_call_original
    expect { get("http://#{"a" * 70}.example.com/") }.to refuse("The connection to the site failed.")
  end

  it "says what the site answered when there is nothing to have" do
    site.answer("/closed", status: 403)
    site.answer("/broken", status: 500)
    site.answer("/file", "%PDF", type: "application/pdf")

    expect { get("http://example.com/gone") }.to refuse("The site has no page at that address (404).")
    expect { get("http://example.com/closed") }.to refuse(/did not let Folio in \(403\)/)
    expect { get("http://example.com/broken") }.to refuse("The site answered with an error (500).")
    expect { get("http://nobody.example.com/") }.to refuse("There is no site at that address.")
    expect { get("http://example.com/file", types: %w[text/html]) }
      .to refuse("There is no web page at that address, but a file (application/pdf).")
  end
end
