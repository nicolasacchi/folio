# Who made a highlight, note or bookmark. Several readers share one Kindle
# and each keeps a sidecar of their own for a book (see
# AddUserToReadingStates), so an annotation is one reader's. Nullable:
# nobody's is an annotation no named reader's sidecar holds, and a clipping
# whose sidecar has not been read yet (My Clippings.txt names no reader).
#
# No row gets a reader here: who made an annotation is only written in the
# sidecar bundles, which BackfillAnnotationReadersJob reads again
# (`rake reading:backfill_annotation_readers`).
#
# Adding a foreign key rebuilds `annotations` on SQLite. That is safe for
# this table because no other table references it (see AddNameToUsers for
# what a rebuild does to the tables that are referenced); `users` and
# `devices` are not touched.
class AddUserToAnnotations < ActiveRecord::Migration[8.1]
  def change
    add_reference :annotations, :user, null: true, index: true, foreign_key: { on_delete: :nullify }
  end
end
