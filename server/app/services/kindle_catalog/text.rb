require "cgi"

module KindleCatalog
  # Everything that crosses to the Kindle is plain text: scrubbed of invalid
  # bytes, control characters turned into spaces, squished and cut to a length
  # by characters. No HTML ever leaves the server (the kindled page escapes
  # what it draws, this is the second line).
  module Text
    ELLIPSIS = "…".freeze
    # FTS5 highlight markers used for catalog snippets (see BookSearch::MARKS):
    # control characters, so text inside a book can never pass for a hit.
    HIT_OPEN = "\u0002".freeze
    HIT_CLOSE = "\u0003".freeze

    module_function

    def clean(value, max)
      value.to_s.scrub("").gsub(/[[:cntrl:]]/, " ").squish.truncate(max, omission: ELLIPSIS)
    end

    # A description is cut here before it is looked at: only a blurb of it is
    # kept, and a hostile one must not cost more than a bounded amount.
    PLAIN_INPUT_MAX = 20_000

    # HTML in, plain text out: tags dropped, entities decoded, then cleaned.
    def plain(html, max)
      html = drop_blocks(html.to_s.scrub("").first(PLAIN_INPUT_MAX))
      text = ActionController::Base.helpers.strip_tags(html)
      clean(CGI.unescapeHTML(text.to_str), max)
    end

    # The sanitizer drops the tags of a script or style but keeps their text,
    # so the whole block goes first. One pass left to right: an opener with no
    # closing tag is left alone (and, since no later one can close either, it
    # is not searched for again), so the cost stays linear.
    def drop_blocks(html)
      out = +""
      pos = 0
      unclosed = []
      while (open = html.match(BLOCK_OPEN, pos))
        tag = open[1].downcase
        close = unclosed.include?(tag) ? nil : html.match(/<\/#{tag}\s*>/i, open.end(0))
        if close
          out << html[pos...open.begin(0)]
          pos = close.end(0)
        else
          unclosed << tag
          out << html[pos...open.end(0)]
          pos = open.end(0)
        end
      end
      out << html[pos..]
    end

    BLOCK_OPEN = /<(script|style)\b/i

    # A search term as the catalog takes it: control characters out, trimmed,
    # at most 80 bytes, cut at a character boundary.
    def query(value)
      return "" unless value.is_a?(String)

      value.scrub("").gsub(/[[:cntrl:]]/, " ").squish.byteslice(0, 80).to_s.scrub("")
    end

    # "3,412 books", "1 book".
    def count_words(count, noun)
      "#{ActiveSupport::NumberHelper.number_to_delimited(count)} #{count == 1 ? noun : noun.pluralize}"
    end

    # A snippet from BookSearch (hits wrapped in HIT_OPEN/HIT_CLOSE) as a list
    # of [text, is_hit] pairs, 240 characters in all at most. nil when there
    # is nothing to show.
    def snippet_pairs(raw, max: 240)
      pairs = []
      left = max
      raw.to_s.scrub("").scan(/#{HIT_OPEN}(.*?)#{HIT_CLOSE}|([^#{HIT_OPEN}#{HIT_CLOSE}]+)/mo) do |hit, plain|
        break if left <= 0

        chunk = piece(hit || plain).first(left)
        next if chunk.empty?

        pairs << [ chunk, !hit.nil? ]
        left -= chunk.length
      end
      pairs.presence
    end

    # Whitespace runs collapse but the edges stay: a space beside a hit keeps
    # the words apart.
    def piece(value)
      value.to_s.gsub(/[[:cntrl:]]/, " ").gsub(/\s+/, " ")
    end
  end
end
