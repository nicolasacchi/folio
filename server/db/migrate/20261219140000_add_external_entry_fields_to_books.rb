# File-less catalog entries ("external books"): books the owner owns in a
# store's own reader (typically DRM-protected purchases) that Folio cannot
# hold as a usable file. A book row with no book_files is legal; this adds the
# flag that says "that is intentional" plus the facts worth keeping.
class AddExternalEntryFieldsToBooks < ActiveRecord::Migration[8.1]
  def change
    change_table :books, bulk: true do |t|
      t.boolean :external_entry, null: false, default: false
      t.string :store
      t.string :external_url
      t.date :purchased_on
      t.boolean :drm_free_available, null: false, default: false
      t.string :drm_free_hint
      t.text :note
    end
    add_index :books, :external_entry
    add_index :books, :drm_free_available
  end
end
