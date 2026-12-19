namespace :drm do
  desc "Queue read-only DRM detection (InspectDrmJob) for every book file not inspected yet"
  task inspect: :environment do
    pending = BookFile.drm_unchecked.count
    InspectDrmJob.perform_later
    puts "queued InspectDrmJob for #{pending} uninspected book files (batches of #{InspectDrmJob::BATCH_SIZE})"
  end
end

namespace :drm do
  desc "Report-only: count what drm:inspect would record per verdict, without writing anything"
  task report: :environment do
    tally = Hash.new(0)
    BookFile.drm_unchecked.find_each do |file|
      next unless File.file?(file.absolute_path)

      tally[Library::Drm.detect(file.absolute_path, file.format) || "unreadable"] += 1
    end
    tally.sort.each { |verdict, count| puts format("%-14s %d", verdict, count) }
    puts "nothing uninspected" if tally.empty?
  end
end
