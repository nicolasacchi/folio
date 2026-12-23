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

  desc "How well a passage's text finds its Kindle position in each half of the delivered files, measured on the " \
       "highlights made on Kindles and the places saved on the website. Prints numbers only, changes nothing."
  task measure_positions: :environment do
    halves = { kf8: "KF8", mobi6: "MOBI6" }
    # Memory only: neither the database nor the anchor cache is written.
    indexes = Hash.new do |known, (path, half)|
      known[[ path, half ]] = begin
        Reader::Anchor.build(Library::Mobi.raw_text(path, half: half))
      rescue Library::Mobi::Unsupported, SystemCallError
        nil
      end
    end
    # Signed errors in bytes, the found place minus the true one.
    report = lambda do |errors, limits|
      sizes = errors.map(&:abs).sort
      next "nothing to compare" if sizes.empty?

      within = limits.map { |limit| "#{sizes.count { |size| size <= limit }} within #{limit}" }
      "#{within.join(', ')}; median #{sizes[sizes.size / 2]}, from #{errors.min} to #{errors.max} bytes"
    end

    highlights = Annotation.highlights.with_content.matched.where(source: %w[sidecar clippings])
      .where.not(position_start: nil).includes(book: :book_files).to_a
    puts "Highlights with a position and a text: #{highlights.size} in #{highlights.map(&:book_id).uniq.size} books"
    halves.each do |half, label|
      unreadable = missing = repeated = 0
      errors = []
      highlights.each do |highlight|
        path = highlight.book.kindle_file&.delivery_path
        index = path && indexes[[ path, half ]]
        letters = Reader::Anchor.letters_of(highlight.content)[0, Reader::Anchor::NEEDLE_LENGTH].b
        hits = index.nil? || letters.empty? ? [] : Reader::Anchor.find_all(index.letters, letters)
        if index.nil?
          unreadable += 1
        elsif hits.empty?
          missing += 1
        else
          repeated += 1 if hits.many?
          errors << hits.map { |at| Reader::Anchor.offset_at(index.letter_offsets, at) - highlight.position_start }.min_by(&:abs)
        end
      end
      puts "#{label}: #{errors.size} found (#{repeated} in more than one place, the nearest counts), " \
           "#{missing} not found, #{unreadable} without this half"
      puts "  #{report.call(errors, [ 5, 50, 500, 1500 ])}"
    end

    places = Reader::WebPlace.places.select(:id, :book_id, :fraction, :context).includes(book: :book_files).to_a
    exact = windows = 0
    fallbacks = places.filter_map do |place|
      passage = place.context.is_a?(Hash) ? place.context.values_at("exact", "before", "after") : []
      path = place.book.kindle_file&.delivery_path
      index = path && passage.first.present? && indexes[[ path, :kf8 ]]
      next unless index

      true_offset = Reader::Anchor.locate_in(index, passage[0], before: passage[1], after: passage[2])
      next unless true_offset

      needle = Reader::Anchor.letters_of(passage[0])[0, Reader::Anchor::NEEDLE_LENGTH].b
      index.letters.include?(needle) ? exact += 1 : windows += 1
      next unless place.fraction

      length = Library::Mobi.text_length(path, half: :kf8)
      [ Reader::WebPlace.estimate(place.fraction, length) - true_offset, length ]
    end
    puts "Website places: #{places.size}; found in KF8 by their text: #{exact} word for word, #{windows} piece by piece"
    puts "Fraction alone, against the place of the text: #{report.call(fallbacks.map(&:first), [ 1500, 5000, 15_000 ])}"
    next if fallbacks.empty?

    worst = fallbacks.map { |error, length| error.abs * 100.0 / length }.max
    puts "  at most #{worst.round(2)}% of the book"
  end
end
