# One initial ReadingSample per existing reading_states row, so history has a
# starting point for books read before samples existed. Idempotent: a
# book+device that already has any sample is left alone, and rows without a
# parsed position/percent record nothing. Web-device states are skipped (see
# ReadingSample.record_from_state). Run via `rake reading:backfill_samples`.
class BackfillReadingSamplesJob < ApplicationJob
  queue_as :default

  def perform
    created = 0
    ReadingState.includes(:book, :device).find_each do |state|
      next if ReadingSample.exists?(book_id: state.book_id, device_id: state.device_id)

      created += 1 if ReadingSample.record_from_state(state)
    end
    Rails.logger.info("BackfillReadingSamplesJob: #{created} sample(s) created")
    created
  end
end
