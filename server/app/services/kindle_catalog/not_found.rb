module KindleCatalog
  # An unknown key, letter, digest or book. The API answers 404 `not_found`.
  class NotFound < StandardError; end
end
