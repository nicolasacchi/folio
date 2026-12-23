# Where a page saved on the website sits in the file a Kindle holds (see
# Reader::WebPlace): a byte offset into its text, that text's length, and
# whether the page itself was found or only estimated. kindle_sha256 is the
# file they count in, kindle_located_for the updated_at of the save they were
# made from; both are set and the offset is null when the page has no place
# in that file. All null: not worked out yet.
class AddKindlePlaceToReaderPositions < ActiveRecord::Migration[8.1]
  def change
    add_column :reader_positions, :kindle_position, :integer
    add_column :reader_positions, :kindle_length, :integer
    add_column :reader_positions, :kindle_exact, :boolean
    add_column :reader_positions, :kindle_sha256, :string
    add_column :reader_positions, :kindle_located_for, :datetime
  end
end
