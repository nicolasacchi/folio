# One `.sdr` sidecar bundle (tar.gz) per book, per device, per reader: a
# reader's own bookmark, highlights and notes in that book on that device.
# +user+ is whose it is; nobody's (NULL) is the sidecar of a shared book that
# no named reader has opened yet, and every row of a Kindle that does not
# name readers. A Kindle is only ever offered the rows of one reader: the
# newest +content_mtime+ across that reader's devices wins (see
# Book#latest_reading_state).
# The progress fields are best-effort extractions from the bundle (see
# Library::SidecarProgress); content_mtime is always a reliable
# last-read-activity signal regardless. +kindle_sha256+ is the file the offsets
# in the bundle count in (see Reader::KindleText); NULL when the Kindle did not
# say: then it is the file it is given now.
class ReadingState < ApplicationRecord
  belongs_to :book
  belongs_to :device
  belongs_to :user, optional: true

  serialize :sidecar_files, coder: JSON

  validates :path, presence: true
  validates :content_mtime, presence: true
  validates :sha256, presence: true
  validates :size, presence: true
  # One row per book, device and reader, nobody's included (the database
  # needs two indexes to say the same, see AddUserToReadingStates).
  validates :user_id, uniqueness: { scope: %i[book_id device_id] }

  # Live position updates on the book page and the reading feed.
  broadcasts_refreshes_to :book
  broadcasts_refreshes_to ->(_state) { "reading" }

  after_destroy :remove_from_disk

  # The row a bundle of +user+ uploaded by +device+ belongs in: theirs when
  # they have one. Otherwise the first named reader of a shared book
  # (+shared+: its delivery has no owner) takes over nobody's row, which is
  # the bookmark the Kindle had before anybody was named, as long as no
  # reader has a row of their own there. Otherwise a new row.
  def self.for_upload(book:, device:, user:, shared:)
    rows = where(book: book, device: device)
    own = rows.find_by(user_id: user&.id)
    return own if own

    if user && shared && !rows.where.not(user_id: nil).exists? && (nobodys = rows.find_by(user_id: nil))
      nobodys.hand_to!(user)
      return nobodys
    end
    rows.new(user: user)
  end

  # A book on a Kindle got an owner: nobody's bookmark there becomes theirs,
  # unless they already have one of their own.
  def self.give_nobodys!(book_id:, device_id:, user:)
    rows = where(book_id: book_id, device_id: device_id)
    return if rows.exists?(user_id: user.id)

    rows.find_by(user_id: nil)&.hand_to!(user)
  end

  def absolute_path
    Library.reading_states_root.join(path)
  end

  # The half of the Kindle file (see Library::Mobi) that last_position counts
  # in: the Kindle names a sidecar's position file after the text it opened.
  # nil when the bundle is not read yet or holds neither.
  def text_half
    names = Array(sidecar_files)
    if names.any? { |name| name.end_with?(".azw3f") }
      :kf8
    elsif names.any? { |name| name.end_with?(".mbs", ".mbp") }
      :mobi6
    end
  end

  # Who this state's reading counts for: its reader, and for nobody's state
  # the owner of the book on that device, if it has one.
  def reader
    user || Delivery.find_by(book_id: book_id, device_id: device_id)&.owner
  end

  # Replaces the bundle. The bytes go to the row's own file (named after
  # book, device and reader, see Library.reading_state_path) in one rename,
  # so a download in flight never reads half a bundle.
  # +kindle_sha256+: the version of the book the bundle's offsets count in.
  def store!(bytes, content_mtime:, kindle_sha256: nil)
    previous = absolute_path if path.present?
    target = Library.reading_state_path(book, device, user)
    FileUtils.mkdir_p(target.dirname)
    scratch = Pathname.new("#{target}.tmp-#{SecureRandom.hex(8)}")
    File.binwrite(scratch, bytes)
    File.rename(scratch, target)
    update!(
      path: target.relative_path_from(Library.reading_states_root).to_s,
      content_mtime: content_mtime,
      kindle_sha256: kindle_sha256,
      size: bytes.bytesize,
      sha256: Digest::SHA256.hexdigest(bytes)
    )
    FileUtils.rm_f(previous) if previous && previous != target
    self
  end

  # Makes the row +reader+'s (nil: nobody's again); its bundle moves to the
  # file of that name once the change is committed.
  def hand_to!(reader)
    from = absolute_path
    target = Library.reading_state_path(book, device, reader)
    update!(user: reader, path: target.relative_path_from(Library.reading_states_root).to_s)
    once_committed { File.rename(from, target) if from != target && File.exist?(from) }
    self
  end

  # The reader is being deleted. What they read on a Kindle stays in the
  # household as nobody's bookmark, unless the book already has one there:
  # then theirs goes, file included. A position the web reader wrote back for
  # them is as private as their web reading and always goes.
  def release!
    if device.kind == "web" || ReadingState.exists?(book_id: book_id, device_id: device_id, user_id: nil)
      destroy!
    else
      hand_to!(nil)
    end
  end

  private

  # File work that goes with a change of rows waits until every open
  # transaction has committed (and runs at once when none is open). A
  # transaction that rolls back later, such as the deletion of a user failing
  # after their states were released, brings the rows back, and each must
  # still find its bundle where its path says. Renames and removals queue
  # here in the order they were asked for.
  def once_committed(&work)
    ActiveRecord.after_all_transactions_commit(&work)
  end

  def remove_from_disk
    file = absolute_path
    once_committed { FileUtils.rm_f(file) }
  end
end
