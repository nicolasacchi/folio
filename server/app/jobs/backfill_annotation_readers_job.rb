# Who made each highlight and note already in Folio. Every sidecar bundle of
# a Kindle is read again as its reader's (Library::SidecarAnnotations
# .import_bundle): the annotations it holds get their positions and that
# reader. Idempotent: an import only fills blanks and never changes a reader
# once set, so a second run touches nothing; a state whose bundle file is
# missing is passed over. Run via `rake reading:backfill_annotation_readers`.
class BackfillAnnotationReadersJob < ApplicationJob
  queue_as :default

  def perform
    touched = 0
    ReadingState.where(device_id: Device.physical.select(:id)).includes(:book, :device, :user).find_each do |state|
      touched += Library::SidecarAnnotations.import_bundle(state)
    end
    Rails.logger.info("BackfillAnnotationReadersJob: #{touched} annotation(s) created or enriched")
    touched
  end
end
