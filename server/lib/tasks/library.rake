namespace :library do
  desc "Re-read library files that changed on disk (their paths on standard input, one per line) " \
       "and queue new conversions of the copies made from them"
  task refresh: :environment do
    counts = Library::Scan.refresh($stdin.each_line(chomp: true).reject(&:blank?))
    puts counts.map { |name, count| "#{name}: #{count}" }.join(", ").presence || "no paths given"
  end
end
