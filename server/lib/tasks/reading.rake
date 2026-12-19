namespace :reading do
  desc "Queue BackfillReadingSamplesJob: one initial reading sample per existing reading_states row (idempotent)"
  task backfill_samples: :environment do
    BackfillReadingSamplesJob.perform_later
    puts "queued BackfillReadingSamplesJob"
  end
end
