namespace :reading do
  desc "Queue BackfillReadingSamplesJob: one initial reading sample per existing reading_states row (idempotent)"
  task backfill_samples: :environment do
    BackfillReadingSamplesJob.perform_later
    puts "queued BackfillReadingSamplesJob"
  end

  desc "Queue BackfillAnnotationReadersJob: every Kindle sidecar read again, so each highlight and note gets its reader (idempotent)"
  task backfill_annotation_readers: :environment do
    BackfillAnnotationReadersJob.perform_later
    puts "queued BackfillAnnotationReadersJob"
  end
end
