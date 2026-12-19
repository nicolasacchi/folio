# Append-only reading history: one row each time a book's position or
# percent actually changed on a device (see ReadingSample.record). Lets the
# app derive sessions, streaks and finish dates without touching the single
# overwritten reading_states row per book+device.
class CreateReadingSamples < ActiveRecord::Migration[8.1]
  def change
    create_table :reading_samples do |t|
      t.references :book, null: false, foreign_key: true
      t.references :device, null: false, foreign_key: true
      # Only set for web samples (positions are per user there).
      t.references :user, null: true, foreign_key: true
      # When the reading happened, as far as we trust it: the reported
      # mtime clamped to the server's receive time.
      t.datetime :sampled_at, null: false
      # The mtime exactly as the device reported it (diagnostics only).
      t.datetime :content_mtime
      t.float :progress_percent
      t.integer :last_position
      t.string :source, null: false, default: "kindle"
      t.timestamps
    end
    add_index :reading_samples, [ :book_id, :device_id, :sampled_at ], name: "index_reading_samples_on_series"
    add_index :reading_samples, :sampled_at
  end
end
