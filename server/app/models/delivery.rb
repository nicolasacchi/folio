# A book queued for a specific device. The device manifest only lists
# queued books — with a multi-thousand-book library the Kindle can't
# (and shouldn't) mirror everything, so "Send to Kindle" is an explicit
# act, like Amazon's own delivery model. `delivered_at` flips when the
# device actually downloads the file.
#
# Removal mirrors delivery: `evict_requested_at` puts the book in the
# manifest's `removals` list, the daemon deletes the file and acks, and
# `removed_at` closes the loop (the row stays as on-device history).
#
# `variant` is this device's per-delivery choice (see
# BookFile#delivery_path): "auto" prefers the OCR companion when a scan
# has one; "original" bypasses it for the untouched scan; "text" prefers
# the text-companion AZW3 (see Library::TextCompanion, TextCompanionJob),
# falling back to the "auto" chain until that build lands. Changing it
# needs no extra plumbing: the manifest recomputes delivery_sha256 with it
# on every poll, so a sha change alone triggers a re-fetch (see
# DeliveriesController#create).
class Delivery < ApplicationRecord
  VARIANTS = %w[auto original text].freeze

  belongs_to :book
  belongs_to :device

  validates :book_id, uniqueness: { scope: :device_id }
  validates :variant, inclusion: { in: VARIANTS }

  before_create :claim_filename

  # Queue and on-device state ignores rows already removed from the device.
  scope :active, -> { where(removed_at: nil) }
  scope :pending, -> { active.where(delivered_at: nil, evict_requested_at: nil) }
  scope :delivered, -> { active.where.not(delivered_at: nil) }
  scope :on_device, -> { delivered.where(evict_requested_at: nil) }
  scope :evict_requested, -> { active.where.not(evict_requested_at: nil) }
  scope :removed, -> { where.not(removed_at: nil) }

  # Queue/device pages morph-refresh whenever any delivery changes state;
  # the book page's send/remove buttons follow along.
  broadcasts_refreshes_to ->(_delivery) { "deliveries" }
  broadcasts_refreshes_to :book

  def delivered? = delivered_at.present?
  def evict_requested? = evict_requested_at.present?
  def removed? = removed_at.present?

  def status
    return "removed" if removed?
    return "removing" if evict_requested?
    return "on device" if delivered?
    "queued"
  end

  def request_eviction!(reason)
    update!(evict_requested_at: Time.current, evict_reason: reason)
  end

  def cancel_eviction!
    update!(evict_requested_at: nil, evict_reason: nil)
  end

  def mark_removed!
    update!(removed_at: Time.current)
  end

  # "Send to Kindle" on a book that was previously removed re-arms the row.
  # Its name is decided afresh, against what the other active deliveries hold
  # now — never by taking a plain name another book already sits on. A row
  # that is only evict-requested is still on the Kindle under its stored
  # name: re-sending it just cancels the eviction and keeps that name.
  def reactivate!
    was_removed = removed?
    update!(delivered_at: nil, evict_requested_at: nil, evict_reason: nil, removed_at: nil)
    return unless was_removed

    claim_filename
    save! if disambiguated_changed?
  end

  private

  # Decides whether this delivery gets the " [<first 6 of public_id>]" suffix:
  # it does when the plain name's stem is already held by another active
  # delivery of the device. The decision is stored (true or false; NULL while
  # the book has no Kindle file yet — Device#delivery_filenames then takes it
  # when a name first exists) and kept until the delivery is removed, so
  # removing, re-sending or converting some other book later can never rename
  # a book that is already on the Kindle.
  def claim_filename
    name = book&.kindle_file&.delivery_filename(variant: variant)
    self.disambiguated = name.present? ? device.filename_stem_taken?(name, except: self) : nil
  end
end
