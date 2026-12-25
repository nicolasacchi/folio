# Where a user last left off in the in-browser reader for a given book.
# One row per (book, user, variant) — distinct from ReadingState, which
# tracks per-device .sdr sync state parsed off a physical Kindle.
#
# `variant` splits pagination that genuinely differs: "" covers ocr/raw/
# none (they all paginate identically), "text" is the separate text-only
# companion (see Library::TextCompanion) — a different underlying file
# with its own, incompatible cfis.
#
# +cfi_sha256+ is the file the cfi is a place in; NULL for the file there is
# now. In any other one the page is found by the words in +context+.
#
# The kindle_* columns say where the place is in the book's Kindle file; they
# are Reader::WebPlace's.
class ReaderPosition < ApplicationRecord
  VARIANTS = [ "", "text" ].freeze

  belongs_to :book
  belongs_to :user

  # Renderer-specific extras (e.g. the foliate-js TOC item at the saved
  # position) — opaque to the server, just round-tripped for the client.
  serialize :context, coder: JSON

  validates :variant, inclusion: { in: VARIANTS }
  validates :user_id, uniqueness: { scope: [ :book_id, :variant ] }

  # The cfi, when it is a place in the file +sha256+; nil when it is one in
  # another version of the book, where it would open somewhere else or not at
  # all.
  def cfi_in(sha256)
    cfi if cfi_sha256.nil? || cfi_sha256 == sha256
  end
end
