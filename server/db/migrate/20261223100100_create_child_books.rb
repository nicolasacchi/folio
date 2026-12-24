# The books a parent added to a child's catalog (allowed) or hid from it, one
# row per child and book. See ChildCatalog for what else is in the catalog.
#
# The foreign keys have no ON DELETE on purpose: a later migration that rebuilds
# `users` or `books` then fails instead of silently emptying this table. The
# models delete the rows (dependent: :delete_all).
class CreateChildBooks < ActiveRecord::Migration[8.1]
  def change
    create_table :child_books do |t|
      t.references :user, null: false, foreign_key: true, index: false
      t.references :book, null: false, foreign_key: true
      t.boolean :allowed, null: false
      t.timestamps
      t.index %i[user_id book_id], unique: true
    end
  end
end
