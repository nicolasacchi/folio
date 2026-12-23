namespace :kindle do
  desc "Find prepared Kindle copies that lost their cover (book has one, copy has no resolvable embedded cover) " \
       "and re-enqueue PrepareKindleFileJob. Dry-run unless APPLY=1."
  task reprepare_missing_covers: :environment do
    apply = ENV["APPLY"] == "1"
    found = 0
    BookFile.where.not(prepared_path: [ nil, "" ]).includes(:book).find_each do |file|
      next unless Library::KindlePrep.preparable?(file) # DRM files are never touched
      next unless file.book.cover?
      next if file.prepared_source_sha256.nil? # already marked for rebuild
      next unless File.file?(file.prepared_absolute_path)
      next if Library::KindlePrep.embedded_cover?(file.prepared_absolute_path)

      found += 1
      puts "#{apply ? 'requeue' : 'would requeue'} #{file.book.public_id} (book #{file.book_id}, file #{file.id})"
      next unless apply

      # Marks the copy stale (prepared_fresh? compares this to sha256), so
      # the job does a real rebuild instead of its "already current" no-op.
      file.update_columns(prepared_source_sha256: nil)
      PrepareKindleFileJob.perform_later(file.book_id)
    end
    puts "#{found} prepared copies without a resolvable cover#{apply ? ' re-enqueued' : ' (dry run; APPLY=1 to re-enqueue)'}"
  end
end
