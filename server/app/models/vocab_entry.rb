# A word a reader looked up in the in-browser dictionary (see
# LookupsController#show), captured into a per-book/per-user "vocab
# notebook" — see VocabEntriesController. GET /lookup itself never writes
# one of these; the reader auto-POSTs to VocabEntriesController#create
# once a lookup actually resolves (reader_controller.js's "Vocab notebook
# capture" section). The words looked up on a Kindle come in with its uploads
# (see Library::Vocabulary), some of them long after the lookup: looked_up_at
# says when that was, and is empty on the rows from before that column.
#
# book_id is nullable — a lookup need not happen from inside a book's
# reader session — but (user, book, lemma, lang) is still the dedupe key
# (see .upsert_lookup): looking the same word up again in the same book
# refreshes the existing row instead of creating a duplicate.
class VocabEntry < ApplicationRecord
  belongs_to :user
  belongs_to :book, optional: true

  validates :word, presence: true
  validates :lemma, presence: true
  validates :lang, presence: true, inclusion: { in: Dictionary::SUPPORTED_LANGS }

  scope :recent, -> {
    order(Arel.sql("COALESCE(vocab_entries.looked_up_at, vocab_entries.updated_at) DESC"), id: :desc)
  }

  def last_looked_up_at = looked_up_at || updated_at

  # Upserts by the (user, book, lemma, lang) dedupe key: a repeat lookup of
  # a word already in the notebook refreshes word/context/gloss/updated_at
  # in place rather than creating a duplicate row (context/gloss are only
  # overwritten when the new lookup actually supplied one, so a later
  # lookup that couldn't capture context doesn't blank out a good one from
  # an earlier save).
  #
  # +looked_up_at+: when it was, for a lookup Folio hears of later. One older
  # than what the notebook has changes neither the word nor its context.
  # +keep_gloss+: the gloss only fills an empty one.
  def self.upsert_lookup(user:, word:, lemma:, lang:, book_id: nil, context: nil, gloss: nil,
                         looked_up_at: Time.current, keep_gloss: false)
    entry = find_or_initialize_by(user_id: user.id, book_id: book_id, lemma: lemma, lang: lang)
    entry.looked_up_at ||= entry.updated_at
    if entry.looked_up_at.nil? || looked_up_at >= entry.looked_up_at
      entry.word = word
      entry.context = context if context.present?
      entry.looked_up_at = looked_up_at
    end
    entry.gloss = gloss if gloss.present? && !(keep_gloss && entry.gloss.present?)
    entry.save!
    entry
  rescue ActiveRecord::RecordNotUnique
    # Lost a create race against a concurrent identical lookup — the row
    # that won already carries the same dedupe key, so just hand it back.
    find_by!(user_id: user.id, book_id: book_id, lemma: lemma, lang: lang)
  end

  # Takes in +other+, the same reader's entry of the same word, and removes it:
  # the later lookup of the two counts, and what it lacks comes from the other.
  def absorb!(other)
    older, newer = [ self, other ].sort_by(&:last_looked_up_at)
    merged = { word: newer.word, context: newer.context.presence || older.context,
               gloss: gloss.presence || other.gloss, looked_up_at: newer.last_looked_up_at }
    transaction do
      other.destroy!
      update!(merged)
    end
  end
end
