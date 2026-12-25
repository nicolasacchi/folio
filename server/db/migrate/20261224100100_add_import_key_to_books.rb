# The key a program sends a book under (see Library::Import): the same key again
# is a new version of the same book. NULL for every other book.
#
# The way down is a raw DROP COLUMN because remove_column rebuilds the table:
# see AddNameToUsers.
class AddImportKeyToBooks < ActiveRecord::Migration[8.1]
  def up
    add_column :books, :import_key, :string
    add_index :books, :import_key, unique: true
  end

  def down
    remove_index :books, :import_key
    execute "ALTER TABLE books DROP COLUMN import_key"
  end
end
