# A parent's word on one book for one child: added to the child's catalog
# (allowed) or hidden from it. Without a row, the book's category and its owner
# decide (see ChildCatalog).
#
# Every change touches the child: users.updated_at is what the Kindle's probe
# (Device#queue_version) and the child's cached picks follow.
class ChildBook < ApplicationRecord
  belongs_to :user, touch: true
  belongs_to :book

  validates :book_id, uniqueness: { scope: :user_id }
  validates :allowed, inclusion: { in: [ true, false ] }
end
