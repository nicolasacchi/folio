require "net/http"
require "ipaddr"
require "resolv"

# How Folio gets something from the web: the catalogs of Library::Enrich, and
# the pages and pictures of Library::WebBook, whose addresses come from a
# person or from the page itself. None of them may lead into the home network
# (SSRF): only http and https on their usual ports, and only hosts whose every
# address is public. The connection goes to the very address that was checked,
# so a name that resolves differently a moment later changes nothing, and each
# redirect is checked like the first address.
#
# One fetcher has one deadline, for everything it is asked for.
class Library::Fetcher
  # What went wrong, in words for the person who gave the address.
  class Error < StandardError; end
  # Folio does not go to that address.
  class Refused < Error; end

  # url: where it was found, after the redirects. type: "text/html" or the like,
  # in small letters; charset: what the site said of it. Both can be nil. body:
  # the bytes, unpacked.
  Response = Data.define(:url, :type, :charset, :body)

  # Net::HTTP reads the head of an answer, and the lines between the pieces of
  # its body, however long they are. Here the head as a whole has a limit, and
  # then each line.
  module ShortLines
    LIMIT = 64.kilobytes

    def readuntil(...)
      @left = LIMIT if @left.nil? || @in_body
      @in_line = true
      super
    ensure
      @in_line = false
    end

    def read(...)
      @in_body = true
      super
    end

    private

    def rbuf_fill
      before = rbuf_size
      super
      return unless @in_line

      @left -= rbuf_size - before
      raise Error, "The connection to the site failed." if @left.negative?
    end
  end

  class Connection < Net::HTTP
    private

    def connect
      super
      @socket.extend(ShortLines)
    end
  end
  private_constant :ShortLines, :Connection

  DEADLINE = 60.seconds
  PORTS = [ 80, 443 ].freeze
  REDIRECTS = 5
  HEADERS = { "User-Agent" => "Folio/1.0 (personal library; ruby)", "Accept" => "*/*" }.freeze

  NOT_ONE = "Folio only goes to public web addresses (http or https).".freeze
  TOO_SLOW = "The site took too long to answer.".freeze

  # Not public, beyond what IPAddr's own #private?, #loopback? and #link_local?
  # know.
  RESERVED = [
    IPAddr.new("0.0.0.0/8"),       # "this network"
    IPAddr.new("100.64.0.0/10"),   # carrier-grade NAT
    IPAddr.new("192.0.0.0/24"),    # IETF protocol assignments
    IPAddr.new("192.0.2.0/24"),    # TEST-NET-1
    IPAddr.new("192.88.99.0/24"),  # 6to4 relays
    IPAddr.new("198.18.0.0/15"),   # benchmarking
    IPAddr.new("198.51.100.0/24"), # TEST-NET-2
    IPAddr.new("203.0.113.0/24"),  # TEST-NET-3
    IPAddr.new("224.0.0.0/4"),     # multicast
    IPAddr.new("240.0.0.0/4"),     # reserved
    IPAddr.new("2001::/23"),       # IETF protocol assignments, Teredo among them
    IPAddr.new("2001:db8::/32"),   # documentation
    IPAddr.new("2002::/16"),       # 6to4: carries an IPv4 address
    IPAddr.new("3fff::/20")        # documentation
  ].freeze
  # The only part of IPv6 that is routed on the internet.
  GLOBAL_IPV6 = IPAddr.new("2000::/3")

  def initialize(deadline: DEADLINE)
    @deadline = now + deadline
  end

  # Does something else in between, which does not count for the deadline.
  def pause
    started = now
    yield
  ensure
    @deadline += now - started
  end

  # The Response, or an Error. limit: the most bytes it may have. types: the
  # content types that will do; nil takes any.
  def get(url, limit:, types: nil)
    remaining = @deadline - now
    raise Error, TOO_SLOW unless remaining.positive?

    Timeout.timeout(remaining) { follow(url, limit, types) }
  rescue Timeout::Error
    raise Error, TOO_SLOW
  rescue OpenSSL::SSL::SSLError
    raise Error, "No secure connection to the site: its certificate may have expired."
  rescue SocketError, SystemCallError, IOError, Net::ProtocolError, Net::HTTPBadResponse, Net::HTTPHeaderSyntaxError,
         Resolv::ResolvError, Regexp::TimeoutError, Zlib::Error
    raise Error, "The connection to the site failed."
  end

  private

  def now = Process.clock_gettime(Process::CLOCK_MONOTONIC)

  def follow(url, limit, types)
    uri = Library::WebAddress.parse(url) or raise Refused, NOT_ONE
    (REDIRECTS + 1).times do
      answer = request(uri, limit, types)
      return answer if answer.is_a?(Response)

      uri = Library::WebAddress.parse(answer, base: uri) or raise Refused, NOT_ONE
    end
    raise Error, "The site sends Folio from one address to the next without end."
  end

  # The Response, or the address a redirect names. Leaves the block early on
  # purpose: Net::HTTP would read the rest of the body, however long.
  def request(uri, limit, types)
    http = connect(uri)
    http.request(Net::HTTP::Get.new(uri, HEADERS)) do |response|
      return take(response, uri, limit, types)
    end
  ensure
    http.finish if http&.started?
  end

  def connect(uri)
    addresses = public_addresses(uri)
    addresses.each do |address|
      # No proxy, which would look the name up again; the name itself stays
      # for the certificate and the Host header.
      http = Connection.new(uri.hostname, uri.port, nil)
      http.ipaddr = address.to_s
      http.use_ssl = uri.scheme == "https"
      http.open_timeout = 10
      http.read_timeout = 20
      return http.start
    rescue SystemCallError, Net::OpenTimeout
      raise if address.equal?(addresses.last)
    end
  end

  # IPv4 first: many a home has no IPv6.
  def public_addresses(uri)
    raise Refused, NOT_ONE unless PORTS.include?(uri.port)

    addresses = addresses_of(uri.hostname)
    raise Error, "There is no site at that address." if addresses.empty?
    raise Refused, NOT_ONE unless addresses.all? { |address| public?(address) }

    addresses.partition(&:ipv4?).flatten
  end

  def addresses_of(host)
    [ IPAddr.new(host) ]
  rescue IPAddr::Error
    Resolv.getaddresses(host).map { |address| IPAddr.new(address) }
  end

  def public?(address)
    address = address.native
    return false if address.private? || address.loopback? || address.link_local?
    return false if address.ipv6? && !GLOBAL_IPV6.include?(address)

    (RESERVED + own_networks).none? { |range| range.include?(address) }
  end

  # With IPv6 the devices at home have public addresses too, in the same /64 as
  # this machine. In a container these are the networks the container sees.
  def own_networks
    Socket.ip_address_list.filter_map do |own|
      if own.ipv4? then IPAddr.new(own.ip_address)
      elsif !own.ipv6_linklocal? then IPAddr.new(own.ip_address).mask(64)
      end
    end
  end

  def take(response, uri, limit, types)
    case response
    when Net::HTTPRedirection
      response["location"] or raise Error, "The site answered with an error (#{response.code})."
    when Net::HTTPSuccess
      type = response.content_type&.downcase
      if types && !types.include?(type)
        raise Error, "There is no web page at that address, but a file#{" (#{type})" if type}."
      end

      uri.fragment = nil
      Response.new(url: uri.to_s, type: type, charset: charset(response), body: read(response, limit))
    else
      raise Error, refusal(response.code)
    end
  end

  # Not #type_params, which stumbles over what sites write there.
  def charset(response) = response["content-type"].to_s[/charset=["']?([\w-]+)/i, 1]

  def read(response, limit)
    too_large = "It is larger than #{ActiveSupport::NumberHelper.number_to_human_size(limit)}."
    raise Error, too_large if response.content_length.to_i > limit

    body = "".b
    response.read_body do |piece|
      body << piece
      raise Error, too_large if body.bytesize > limit
    end
    body
  end

  def refusal(code)
    case code
    when "401", "402", "403" then "The site did not let Folio in (#{code}). It may need a login or a browser."
    when "404", "410" then "The site has no page at that address (#{code})."
    when "429" then "The site wants Folio to come back later (429)."
    else "The site answered with an error (#{code})."
    end
  end
end
