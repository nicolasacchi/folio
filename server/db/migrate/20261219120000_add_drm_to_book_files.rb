# Result of Library::Drm's read-only header inspection of the file. NULL means
# "not inspected yet" (rows that predate this column are filled in by
# InspectDrmJob); no default on purpose, so a NULL never reads as "clean".
class AddDrmToBookFiles < ActiveRecord::Migration[8.1]
  def change
    add_column :book_files, :drm, :string
    add_column :book_files, :drm_checked_at, :datetime
    # Source file content a conversion was made from: an identical conversion
    # (same bytes, same target) that already failed is not retried by itself.
    add_column :conversions, :source_sha256, :string
  end
end
