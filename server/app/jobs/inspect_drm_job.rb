# Backfills book_files.drm for rows that predate Library::Drm (drm IS NULL),
# in id-ordered batches: read-only header inspection only (see
# Library::Drm). Idempotent — a row already inspected is never selected
# again, and a row whose file is missing on disk stays NULL (to be picked up
# by a later run once the file is back). Walks forward by id, so a file that
# stays unreadable cannot make the job loop.
class InspectDrmJob < ApplicationJob
  queue_as :default

  BATCH_SIZE = 200

  def perform(after_id = 0, batch_size = BATCH_SIZE)
    rows = BookFile.drm_unchecked.where("id > ?", after_id).order(:id).limit(batch_size).to_a
    rows.each do |row|
      row.inspect_drm!
    rescue StandardError => error
      # One bad row must not stop the walk; it stays NULL for a later run.
      Rails.logger.error("InspectDrmJob: book_file #{row.id} failed: #{error.class}: #{error.message}")
    end
    self.class.perform_later(rows.last.id, batch_size) if rows.size == batch_size
  end
end
