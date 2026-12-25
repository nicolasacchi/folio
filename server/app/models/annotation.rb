# A highlight, note or bookmark parsed from a device's "My Clippings.txt"
# (see Library::Clippings). Highlights carry the highlighted passage in
# +content+; notes carry the typed note; bookmarks have no content.
#
# +user+ is who made it: the reader whose sidecar holds it on a Kindle (see
# Library::SidecarAnnotations), the signed-in user in the web reader. Nobody's
# (NULL) is a clipping no reader's sidecar has claimed, and every annotation
# of a sidecar that is nobody's.
#
# A place in a book is one in a certain file: position_start and position_end
# count in the Kindle file +kindle_sha256+ (see Reader::KindleText), and +cfi+
# in the file +cfi_sha256+ the web reader showed. NULL: the file there is now.
# +passage+ is the sentence a Kindle's note was typed in, saved from that file.
class Annotation < ApplicationRecord
  KINDS = %w[highlight note bookmark].freeze
  # Where the row was written from: parsed out of a device's
  # "My Clippings.txt" (see Library::Clippings), or saved directly by the
  # in-browser reader, or extracted from a synced sidecar bundle (see
  # Library::SidecarAnnotations — additive, never deletes).
  SOURCES = %w[clippings web sidecar].freeze
  # Colors offered by the in-browser reader's highlight tool. Only
  # meaningful for source "web" — clippings-sourced rows never carry a
  # color, so this validation is scoped off of `source` and leaves the
  # clippings import path untouched.
  COLORS = %w[yellow blue pink orange].freeze

  belongs_to :book, optional: true
  belongs_to :device
  belongs_to :user, optional: true

  validates :kind, inclusion: { in: KINDS }
  validates :source, inclusion: { in: SOURCES }
  validates :raw_title, presence: true
  validates :fingerprint, presence: true, uniqueness: { scope: :device_id }
  validates :color, inclusion: { in: COLORS }, if: -> { source == "web" && kind == "highlight" }
  validates :color, inclusion: { in: COLORS }, allow_nil: true, if: -> { source == "web" && kind.in?(%w[note bookmark]) }

  scope :matched, -> { where.not(book_id: nil) }
  scope :unmatched, -> { where(book_id: nil) }
  scope :highlights, -> { where(kind: "highlight") }
  scope :notes, -> { where(kind: "note") }
  scope :with_content, -> { where.not(content: [ nil, "" ]) }
  scope :recent, -> { order(added_at: :desc, id: :desc) }
  scope :readable, -> { where(kind: KINDS) }

  def location_label
    return "page #{page}" if page.present? && location_start.blank?
    return nil if location_start.blank?
    range = location_end.present? && location_end != location_start ? "#{location_start}–#{location_end}" : location_start.to_s
    page.present? ? "page #{page} · loc. #{range}" : "loc. #{range}"
  end
end
