# The programs that may send books to the library (see ImportToken): what each
# is called, whose books it sends and the digest of its token.
#
# The foreign key has no ON DELETE on purpose, like the one of child_books: the
# model deletes the rows.
class CreateImportTokens < ActiveRecord::Migration[8.1]
  def change
    create_table :import_tokens do |t|
      t.references :user, null: false, foreign_key: true
      t.string :name, null: false
      t.string :token_digest, null: false
      t.datetime :last_used_at
      t.timestamps
      t.index :token_digest, unique: true
    end
  end
end
