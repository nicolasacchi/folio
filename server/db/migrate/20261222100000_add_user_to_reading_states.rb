# Whose bookmark a sidecar bundle is. Several readers share one Kindle and
# each keeps a sidecar of their own for the same book, so a reading state is
# one row per book, device and reader. Nullable: nobody's is the sidecar of a
# shared book that no named reader has opened yet.
#
# Every existing row becomes the reader's who owns the book on that device
# (deliveries.user_id), when somebody does: until now a Kindle's reading was
# the owner's. Rows of a shared book, of a book no longer delivered there and
# of the web device stay nobody's.
#
# The bundle file is named after the row (Library.reading_state_path):
# `device-<id>.tar.gz` for nobody's, `device-<id>-user-<uid>.tar.gz` for a
# reader's. A row that gets a reader has its file renamed with it, because
# the old name is the one nobody's row of that book and device would write
# to. Files move last, after every statement that can fail, and a failed
# move puts back the ones already made before the transaction rolls back.
#
# Uniqueness takes two indexes: SQLite holds NULLs distinct in a unique
# index, so (book, device, user) alone would allow any number of nobody's
# rows.
#
# Adding a foreign key rebuilds `reading_states` on SQLite. That is safe for
# this table because no other table references it (see AddNameToUsers for
# what a rebuild does to the tables that are referenced); `users` and
# `devices` are not touched.
#
# The way down goes back to one row per book and device: the newest row (by
# content_mtime) stays under the old file name, the others go with their
# files.
class AddUserToReadingStates < ActiveRecord::Migration[8.1]
  NOBODYS_INDEX = "index_reading_states_on_book_id_and_device_id_for_nobody".freeze

  def up
    add_reference :reading_states, :user, null: true, index: true, foreign_key: { on_delete: :nullify }
    remove_index :reading_states, column: [ :book_id, :device_id ]
    add_index :reading_states, [ :book_id, :device_id, :user_id ], unique: true
    add_index :reading_states, [ :book_id, :device_id ], unique: true, where: "user_id IS NULL", name: NOBODYS_INDEX

    owned = select_rows(<<~SQL.squish)
      SELECT reading_states.id, reading_states.path, reading_states.device_id, deliveries.user_id
      FROM reading_states
      INNER JOIN deliveries ON deliveries.book_id = reading_states.book_id
        AND deliveries.device_id = reading_states.device_id
      WHERE deliveries.user_id IS NOT NULL
    SQL
    moves = owned.map do |id, path, device_id, user_id|
      renamed = sibling(path, "device-#{Integer(device_id)}-user-#{Integer(user_id)}.tar.gz")
      execute("UPDATE reading_states SET user_id = #{Integer(user_id)}, path = #{quote(renamed)} WHERE id = #{Integer(id)}")
      [ path, renamed ]
    end
    move_files(moves)
  end

  def down
    rows = select_rows(<<~SQL.squish)
      SELECT id, book_id, device_id, user_id, path FROM reading_states
      ORDER BY book_id, device_id, content_mtime DESC, id DESC
    SQL
    kept, dropped = rows.group_by { |_id, book_id, device_id| [ book_id, device_id ] }.values
      .each_with_object([ [], [] ]) do |group, (first, rest)|
        first << group.first
        rest.concat(group.drop(1))
      end

    execute("DELETE FROM reading_states WHERE id IN (#{dropped.map { |row| Integer(row[0]) }.join(", ")})") if dropped.any?
    moves = kept.filter_map do |id, _book_id, device_id, user_id, path|
      next if user_id.nil?

      renamed = sibling(path, "device-#{Integer(device_id)}.tar.gz")
      execute("UPDATE reading_states SET path = #{quote(renamed)} WHERE id = #{Integer(id)}")
      [ path, renamed ]
    end

    remove_index :reading_states, name: NOBODYS_INDEX
    remove_index :reading_states, column: [ :book_id, :device_id, :user_id ]
    remove_reference :reading_states, :user, index: true, foreign_key: true
    add_index :reading_states, [ :book_id, :device_id ], unique: true

    # A kept row's file may take the name of a dropped row's (nobody's): the
    # rename replaces it, and what is left of the dropped rows goes after.
    move_files(moves)
    survivors = kept.map { |row| row[4] }.to_set - moves.map(&:first) + moves.map(&:last)
    dropped.each { |row| FileUtils.rm_f(absolute(row[4])) unless survivors.include?(row[4]) }
  end

  private

  # +name+ in the directory of +path+ (the book's), as a stored path.
  def sibling(path, name)
    directory = File.dirname(path)
    directory == "." ? name : File.join(directory, name)
  end

  def absolute(path) = Library.reading_states_root.join(path)

  def move_files(moves)
    done = []
    moves.each do |from, to|
      next unless absolute(from).file?

      File.rename(absolute(from), absolute(to))
      done << [ from, to ]
    end
  rescue SystemCallError
    done.reverse_each { |from, to| File.rename(absolute(to), absolute(from)) }
    raise
  end
end
