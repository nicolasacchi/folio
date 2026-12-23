module KindleCatalog
  # Screen keys: their grammar, the 16-hex digests that stand for names, and
  # the letters of the grids.
  module Keys
    LETTERS = ("a".."z").to_a.freeze
    OTHER = "0".freeze
    LETTER = /\A[a-z0]\z/
    DIGEST = /\A\h{16}\z/
    # A public id is 20 lowercase hex characters (Book#assign_public_id).
    PUBLIC_ID = /\A[0-9a-f]{20}\z/
    KEY = /\A([a-z]+)(?::([a-z0-9._]{1,40}))?\z/
    MAX_PART = 40

    module_function

    # First 16 hex characters of SHA-256 over "<kind>\0<name>", the name being
    # the stored string.
    def digest(kind, name)
      Digest::SHA256.hexdigest("#{kind}\0#{name}").first(16)
    end

    # "a".."z", or "0" for anything else. Authors and series are
    # transliterated first (É is under E); titles are not (see the SQL in
    # KindleCatalog::Listing).
    def letter_for(name, transliterate: true)
      char = name.to_s.strip.first.to_s
      char = ActiveSupport::Inflector.transliterate(char, "?").first.to_s if transliterate
      char = char.downcase
      LETTERS.include?(char) ? char : OTHER
    end

    def letter_label(letter)
      letter == OTHER ? "#" : letter.upcase
    end

    # [name, argument] for a well-formed key, else nil.
    def parse(key)
      return nil unless key.is_a?(String) && key.bytesize <= 64

      match = KEY.match(key)
      match && [ match[1], match[2] ]
    end

    # Would kindled accept this key as one the server sends? (At most 40
    # characters of [a-z0-9._] after the colon.)
    def sendable?(key)
      !parse(key).nil?
    end

    # Stored category key "fiction/sf" as the sendable "fiction.sf".
    def category_arg(category)
      category.to_s.tr("/", ".")
    end

    # "fiction.sf" back to ["fiction", "sf"]; nil when it is not a category
    # argument.
    def category_parts(arg)
      root, sub, extra = arg.to_s.split(".", 3)
      return nil if root.blank? || extra
      return nil unless root.match?(/\A[a-z0-9_]+\z/) && (sub.nil? || sub.match?(/\A[a-z0-9_]+\z/))

      [ root, sub ]
    end
  end
end
