# Web sites on this machine, for whatever goes through Library::Fetcher: real
# HTTP over a real socket, with made-up names and public addresses. Every
# connection ends here, and #connections says where it meant to go. With
# `certificate` (of a FakeSite::Authority) it speaks HTTPS.
class FakeSite
  # Signs certificates for names nobody else would sign for.
  class Authority
    attr_reader :certificate

    def initialize
      @key = OpenSSL::PKey::EC.generate("prime256v1")
      @certificate = sign(@key, "/CN=Specs", "basicConstraints" => "CA:TRUE", "keyUsage" => "keyCertSign")
    end

    # => [ certificate, key ]
    def issue(name)
      key = OpenSSL::PKey::EC.generate("prime256v1")
      [ sign(key, "/CN=#{name}", "subjectAltName" => "DNS:#{name}"), key ]
    end

    private

    def sign(key, subject, extensions)
      certificate = OpenSSL::X509::Certificate.new
      certificate.version = 2
      certificate.serial = rand(1..1_000_000)
      certificate.subject = OpenSSL::X509::Name.parse(subject)
      certificate.issuer = @certificate ? @certificate.subject : certificate.subject
      certificate.public_key = key
      certificate.not_before = 1.hour.ago
      certificate.not_after = 1.hour.from_now
      factory = OpenSSL::X509::ExtensionFactory.new
      extensions.each { |name, value| certificate.add_extension(factory.create_extension(name, value)) }
      certificate.sign(@key, "SHA256")
    end
  end

  PUBLIC = "93.184.216.34".freeze

  attr_reader :connections, :requests
  # An address where nobody answers.
  attr_accessor :silent

  def initialize(certificate: nil)
    @server = TCPServer.new("127.0.0.1", 0)
    @tls = OpenSSL::SSL::SSLContext.new.tap { |context| context.add_certificate(*certificate) } if certificate
    @answers = {}
    @connections = []
    @requests = []
    @thread = Thread.new do
      loop { serve(@server.accept) }
    rescue IOError
      nil # closed
    end
  end

  # names: { "example.com" => [ addresses ] }. A block instead is asked at each
  # look-up.
  def stub(example, names = {}, &lookup)
    site = self
    port = @server.addr[1]
    lookup ||= ->(name) { names.fetch(name, []) }
    example.instance_exec do
      allow(Resolv).to receive(:getaddresses) { |name| lookup.call(name) }
      allow(TCPSocket).to receive(:open).and_wrap_original do |original, address, to_port, *|
        site.connections << [ address, to_port ]
        raise Errno::ECONNREFUSED if address == site.silent

        original.call("127.0.0.1", port)
      end
    end
  end

  # path: with the query. A block writes the answer to the socket itself.
  def answer(path, body = "", type: "text/html; charset=utf-8", status: 200, headers: {}, &block)
    @answers[path] = block || lambda do |socket|
      lines = { "Content-Type" => type, "Content-Length" => body.bytesize }.merge(headers).map { |name, value| "#{name}: #{value}\r\n" }
      socket << "HTTP/1.1 #{status} Status\r\n#{lines.join}\r\n" << body
    end
  end

  def redirect(path, to:) = answer(path, status: 302, headers: { "Location" => to })

  def close
    @server.close
    @thread.join
  end

  private

  # One request for each connection.
  def serve(socket)
    Thread.new do
      socket = OpenSSL::SSL::SSLSocket.new(socket, @tls).tap { |tls| tls.sync_close = true }.accept if @tls
      path = socket.gets.to_s.split[1]
      nil until socket.gets.to_s.strip.empty?
      @requests << path
      missing = ->(io) { io << "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n" }
      @answers.fetch(path, missing).call(socket)
    rescue SystemCallError, IOError, OpenSSL::SSL::SSLError
      nil # the client had enough
    ensure
      socket.close
    end
  end
end
