# The owner of a book on a Kindle: the reader who sent it. Nullable: a
# delivery from before reader profiles (or one given back to everyone) is
# shared. A removed user's books become shared again.
#
# Adding a foreign key rebuilds `deliveries` on SQLite. That is safe for this
# table only because no other table references it (see AddNameToUsers for
# what a rebuild does to the tables that are referenced).
class AddUserToDeliveries < ActiveRecord::Migration[8.1]
  def change
    add_reference :deliveries, :user, null: true, index: true, foreign_key: { on_delete: :nullify }
  end
end
