# A word looked up in the dictionary of a Kindle, under the id the Kindle's own
# list of words gives it, which is its place in the book (see Library::Vocabulary).
# It is what a later upload of the same list is compared with, so it stays when
# the reader takes the word out of the notebook, or is deleted: the word does not
# come back. Only the same place with a later time is a lookup of its own.
#
# outcome:
#   waiting  nobody can say yet whose it is; user is empty, and so is book as
#            long as Folio does not have it
#   kept     it went into that reader's notebook (VocabEntry)
#   skipped  in a language Folio has no notebook for, or it has waited too long
#
# passage, the sentence, is only there while the lookup waits. looked_up_at is
# the Kindle's own time, as the list has it (see #happened_at).
class KindleLookup < ApplicationRecord
  OUTCOMES = %w[waiting kept skipped].freeze

  belongs_to :device
  belongs_to :user, optional: true
  belongs_to :book, optional: true

  validates :lookup_key, :word, :looked_up_at, presence: true
  validates :outcome, inclusion: { in: OUTCOMES }

  scope :waiting, -> { where(outcome: "waiting") }

  # When it was, as far as the Kindle's clock can be right: a lookup is not from
  # after the day Folio heard of it.
  def happened_at = [ looked_up_at, created_at ].min
end
