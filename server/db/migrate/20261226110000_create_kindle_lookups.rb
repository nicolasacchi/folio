# The words looked up on a Kindle, each once, as its own dictionary history names
# them. The row stays when the word is taken out of the notebook, so that the same
# history does not bring it back. The user is empty as long as nobody can say whose
# it is, the book as long as Folio does not have it. A word of a reader who is
# deleted stays too, as nobody's: it is not for whoever reads the book next.
class CreateKindleLookups < ActiveRecord::Migration[8.1]
  def change
    create_table :kindle_lookups do |t|
      t.references :device, null: false, foreign_key: { on_delete: :cascade }
      t.references :user, foreign_key: { on_delete: :nullify }
      t.references :book, foreign_key: { on_delete: :nullify }
      t.string :lookup_key, null: false
      t.string :word, null: false
      t.string :stem
      t.string :lang
      t.string :book_title
      t.string :book_author
      t.text :passage
      t.datetime :looked_up_at, null: false
      t.string :outcome, null: false, default: "waiting"
      t.timestamps
    end
    add_index :kindle_lookups, [ :device_id, :lookup_key ], unique: true
    add_index :kindle_lookups, [ :device_id, :outcome ]

    add_column :vocab_entries, :looked_up_at, :datetime
  end
end
