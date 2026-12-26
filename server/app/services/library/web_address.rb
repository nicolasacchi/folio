require "uri"

# Reads a web address as people and pages write it.
module Library::WebAddress
  # The http(s) address in +text+, as a URI, or nil when there is none. +base+
  # is the address of the page it stands on, for a relative one. What is left
  # unescaped (spaces, letters with accents) is escaped.
  def self.parse(text, base: nil)
    escaped = text.to_s.b.strip.gsub(/%(?!\h\h)|[^!#$%&'()*+,\-.\/0-9:;=?@A-Z_a-z~]/n) { |byte| format("%%%02X", byte.ord) }
    # Brackets belong around an IPv6 address and nowhere else.
    escaped = escaped.sub(%r{\A(\w+://)%5B([\h:.]+)%5D}, '\1[\2]')
    uri = base ? URI.join(base, escaped) : URI.parse(escaped)
    uri if uri.is_a?(URI::HTTP) && !uri.hostname.to_s.empty?
  rescue URI::Error
    nil
  end
end
