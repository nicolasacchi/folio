# Which version of a book a place counts in: kindle_sha256 the Kindle file of
# an offset (see Reader::KindleText), cfi_sha256 the file the web reader showed.
# NULL: the file there is now.
#
# The Kindle's rows stay NULL until their file is replaced. Those of the website
# get their file here, because a page that is open says which one it shows, and
# from then on a missing answer means nothing.
class AddVersionsToPlaces < ActiveRecord::Migration[8.1]
  def up
    add_column :reading_states, :kindle_sha256, :string
    add_column :annotations, :kindle_sha256, :string
    add_column :annotations, :cfi_sha256, :string
    add_column :reader_positions, :cfi_sha256, :string

    ids = select_values("SELECT book_id FROM reader_positions UNION " \
                        "SELECT book_id FROM annotations WHERE cfi IS NOT NULL AND book_id IS NOT NULL")
    Book.includes(:book_files).where(id: ids).find_each do |book|
      file = book.readable_file or next
      place = "book_id = #{Integer(book.id)} AND cfi IS NOT NULL"
      execute("UPDATE annotations SET cfi_sha256 = #{quote(file.sha256)} WHERE #{place}")
      execute("UPDATE reader_positions SET cfi_sha256 = #{quote(file.sha256)} WHERE #{place} AND variant = ''")
      execute("UPDATE reader_positions SET cfi_sha256 = #{quote(file.text_sha256)} WHERE #{place} AND variant = 'text'")
    end
  end

  # No other table points at these three, so that a rebuild of them is safe (see
  # AddNameToUsers).
  def down
    remove_column :reader_positions, :cfi_sha256
    remove_column :annotations, :cfi_sha256
    remove_column :annotations, :kindle_sha256
    remove_column :reading_states, :kindle_sha256
  end
end
