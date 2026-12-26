# A book queued for a specific device. The device manifest only lists
# queued books — with a multi-thousand-book library the Kindle can't
# (and shouldn't) mirror everything, so "Send to Kindle" is an explicit
# act, like Amazon's own delivery model. `delivered_at` flips when the
# device actually downloads the file.
#
# `delivered_sha256` is the file it downloaded last, which can be an older
# version of the book than the one there is now.
#
# Removal mirrors delivery: `evict_requested_at` puts the book in the
# manifest's `removals` list, the daemon deletes the file and acks, and
# `removed_at` closes the loop (the row stays as on-device history).
#
# `keep_days` is how many days after it arrived, or was last sent, a book that a
# program sent leaves the device by itself (Deliveries::Expiry). NULL: it stays,
# like every book somebody sent by hand or asked to keep.
#
# `variant` is this device's per-delivery choice (see
# BookFile#delivery_path): "auto" prefers the OCR companion when a scan
# has one; "original" bypasses it for the untouched scan; "text" prefers
# the text-companion AZW3 (see Library::TextCompanion, TextCompanionJob),
# falling back to the "auto" chain until that build lands. Changing it
# needs no extra plumbing: the manifest recomputes delivery_sha256 with it
# on every poll, so a sha change alone triggers a re-fetch (see
# DeliveriesController#create).
#
# `owner` (user_id) is the reader the book on that device belongs to: the one
# who sent it, from the web or from the Kindle. Nobody (NULL) is a shared
# book: every delivery from before reader profiles, and one given back to
# everyone. Owning changes nothing about who may open or remove the book; it
# says whose shelf it sits on and whose reading it is (see #give_to!).
class Delivery < ApplicationRecord
  VARIANTS = %w[auto original text].freeze

  belongs_to :book
  belongs_to :device
  belongs_to :owner, class_name: "User", foreign_key: :user_id, optional: true, inverse_of: :deliveries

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
  scope :shared, -> { where(user_id: nil) }

  # Queue/device pages morph-refresh whenever any delivery changes state;
  # the book page's send/remove buttons follow along.
  broadcasts_refreshes_to ->(_delivery) { "deliveries" }
  broadcasts_refreshes_to :book

  def delivered? = delivered_at.present?
  def evict_requested? = evict_requested_at.present?
  def removed? = removed_at.present?
  # Asked for from the Kindle's own catalog rather than from the web.
  def sent_from_kindle? = requested_via == "kindle"

  def status
    return "removed" if removed?
    return "removing" if evict_requested?
    return "on device" if delivered?
    "queued"
  end

  def request_eviction!(reason)
    update!(evict_requested_at: Time.current, evict_reason: reason)
  end

  # Somebody wants the book to stay after all, and not for some days only.
  def cancel_eviction!
    update!(evict_requested_at: nil, evict_reason: nil, keep_days: nil)
  end

  # The book is not to be deleted now: the device deletes none, or somebody is
  # reading it. Nobody asked for it to stay, so its days go on counting.
  def withdraw_eviction!
    update!(evict_requested_at: nil, evict_reason: nil)
  end

  # days from now, or from when it arrives; nil: for good. Nothing of this is told
  # to the device, and on a book still on its way updated_at is a clock (see
  # #give_to!), so it does not move.
  def keep_for!(days)
    self.keep_days = days
    self.delivered_at = Time.current if days && delivered_at
    save!(touch: false)
  end

  # The last of its days on the device, by the calendar at home. nil for a book
  # that stays, and for one that has not arrived.
  def expires_on
    ReadingSample.local_date(delivered_at + keep_days.days) if delivered_at && keep_days
  end

  def days_over? = expires_on.present? && expires_on < ReadingSample.local_date(Time.current)

  # Did anybody, on a Kindle or on the website, mark a passage of the book or
  # write a note in it?
  def noted? = Annotation.exists?(book_id: book_id, kind: Library::Notes::KINDS)

  def mark_removed!
    update!(removed_at: Time.current)
  end

  # Makes +user+ the owner (nil: the book is shared again). What this Kindle
  # recorded of the book while it was nobody's becomes the new owner's
  # reading, and nobody's bookmark there becomes theirs unless they have one
  # of their own; samples and bookmarks that already belong to a reader stay
  # that reader's, whoever owns the book. False when nothing changed.
  #
  # Only a delivered row has its updated_at moved (the device's queue_version
  # follows, so the Kindle hears of the new owner at its next probe). On a
  # book still on its way updated_at is a clock: the preparation grace
  # (#held_back_for_preparation?) and the catalog's conversion-start grace
  # (KindleCatalog::BookStatus) run from it, and a change of owner must not
  # start either again.
  def give_to!(user)
    return false if user_id == user&.id

    transaction do
      self.owner = user
      save!(touch: delivered?)
      claim_unowned_reading!
    end
    true
  end

  # What this Kindle holds of the book for nobody becomes the owner's: the
  # samples it recorded, and its bookmark (the reading state) unless the
  # owner has one of their own there. The one rule for every way a delivery
  # gets an owner: #give_to!, and a send that creates the delivery or starts
  # a removed one again (Deliveries::Request). Nothing moves for a shared
  # book.
  def claim_unowned_reading!
    return unless owner

    ReadingSample.attribute_unowned!(book_id: book_id, device_id: device_id, user: owner)
    ReadingState.give_nobodys!(book_id: book_id, device_id: device_id, user: owner)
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

  # Is this delivery being held back from the manifest while its Kindle copy
  # is prepared? True for a book the device has not received yet, whose file
  # still needs preparing (or whose text-variant AZW3 companion is still
  # being built), and only for the first PREPARATION_GRACE: after that the
  # raw file is listed as before. `preparing` is File#needs_preparation?,
  # passed in because the manifest has already asked it. The one place both
  # the device manifest and the Kindle catalog ask this question.
  def held_back_for_preparation?(file, preparing: file.needs_preparation?)
    return false if delivered?

    # The grace runs from when preparation became pending: the later of the
    # queueing and the Kindle file's last change (a conversion that lands
    # long after "Send" must not find its grace already used up).
    within_grace = [ updated_at, file.updated_at ].max > Api::V1::ManifestsController::PREPARATION_GRACE.ago
    return false unless within_grace

    preparing || (variant == "text" && file.format == "pdf" && !file.text_kindle_usable?)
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
