# Reader profiles as a Kindle sees them: who reads on the device (the
# manifest's `readers`), which of them a catalog call is made for (`u`), and
# the two things Folio Home shows about a reader, a line of reading numbers
# and a highlight of the day.
#
# A reader is a Folio user. A device knows about readers only while its
# "Reader profiles" switch is on: off, it is told about nobody and no `u`
# names anybody, so the device API answers as it did before profiles.
module ReaderProfiles
  # A reader id as it crosses: the user's numeric id in decimal.
  ID = /\A[0-9]{1,9}\z/
  QUOTE_MAX = 280
  TITLE_MAX = 120

  module_function

  # Every user, the device's main user first, then by id.
  def readers(device)
    return [] unless device.reader_profiles?

    User.order(:id).to_a.partition { |user| user.id == device.main_user_id }.flatten
  end

  # The reader a request names with `u`, or nil (absent, malformed, unknown,
  # or the switch is off): then the call is made for nobody.
  def find(device, id)
    return nil unless device.reader_profiles? && id.is_a?(String) && id.match?(ID)

    User.find_by(id: id.to_i)
  end

  def id_of(user) = user.id.to_s

  # The manifest's three members. default_reader is who kindled starts with
  # when nobody was chosen on the Kindle: the main user when there is one.
  # leave_code is what the Kindle compares the digits with that are typed to
  # leave a child's profile (Device#leave_code_digest); null when none are
  # asked for.
  def manifest(device)
    list = readers(device)
    { readers: list.map { |reader| card(reader, device) }, default_reader: list.first && id_of(list.first),
      leave_code: device.reader_profiles? ? device.leave_code_digest : nil }
  end

  # A highlight is only sent where the Kindle may show highlights at all: the
  # catalog is on for the device and so is its notes switch (which, as the
  # device page says, has no effect while the catalog is off).
  def card(reader, device)
    { id: id_of(reader), name: reader.name, stats: ReadingHistory.reader_summary(reader),
      quote: device.catalog_available? && device.catalog_notes? ? quote(reader) : nil, child: reader.child? }
  end

  # { text:, title: } of one highlight, the same all local day and another
  # the next; nil for a reader with no highlights. Kept in Rails.cache for the
  # day, so a highlight arriving at noon does not change today's. A child's is
  # kept with the highlighted books it was chosen from: once one of them is no
  # longer in their catalog, for whatever reason, another is chosen.
  def quote(reader, date = ReadingSample.local_date(Time.current))
    books = highlights(reader).distinct.pluck(:book_id).sort.join("-") if reader.child?
    Rails.cache.fetch([ "reader-quote", 2, reader.id, date.iso8601, books ].compact, expires_in: 1.day, skip_nil: true) do
      pick_quote(reader, date)
    end
  end

  # The pick is a digest of reader and date over the highlights in id order,
  # so it does not depend on the cache. A passage that fits whole is preferred
  # to one that would be cut.
  def pick_quote(reader, date)
    pool = highlights(reader).where("length(content) <= ?", QUOTE_MAX)
    count = pool.count
    if count.zero?
      pool = highlights(reader)
      count = pool.count
    end
    return nil if count.zero?

    row = pool.includes(:book).order(:id).offset(Digest::SHA256.hexdigest("#{reader.id}/#{date.iso8601}").to_i(16) % count).first
    text = KindleCatalog::Text.clean(row.content, QUOTE_MAX)
    text.presence && { text: text, title: KindleCatalog::Text.clean(row.book.title, TITLE_MAX) }
  end

  # A reader's notes: the highlights they made, and nobody's highlights (no
  # sidecar says whose they are) of the books that are or were theirs on a
  # Kindle, or that they opened in the web reader. Never a highlight that is
  # another reader's, and for a child only those in the books of their catalog.
  def highlights(reader)
    base = Annotation.highlights.with_content
    nobodys = base.where(user_id: nil)
    mine = base.where(user_id: reader.id)
      .or(nobodys.where(book_id: Delivery.where(user_id: reader.id).select(:book_id)))
      .or(nobodys.where(book_id: ReaderPosition.where(user_id: reader.id).select(:book_id)))
    reader.child? ? mine.where(book_id: ChildCatalog.books(reader).select(:id)) : mine
  end
end
