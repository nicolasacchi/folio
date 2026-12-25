# The passages one text has in common with another, for finding a place of the
# one in the other. Both are the letters of an Anchor::Index: letters and
# digits only, folded, binary, every position a byte.
#
# A run is a passage that is in both, as long as it can be. Runs may overlap:
# the end of one and the start of the next can be the same words (the "Then" a
# paragraph begins with, and the one put in before it), and only whoever asks
# knows whether the words before or after a letter matter.
#
# Built once for two texts, then asked for as many places as there are. The
# unchanged start and end of the text cost nothing to speak of; what lies
# between is looked up letter by letter.
class Reader::UnchangedRuns
  Run = Struct.new(:old_start, :new_start, :length) do
    def old_end = old_start + length
    def new_end = new_start + length
    def cover?(position) = position >= old_start && position < old_end
    def map(position) = new_start + position - old_start
  end

  # Letters looked up at once. A run shorter than twice this may be missed.
  WINDOW = 24
  # A run this long is the passage itself wherever it stands. A shorter one can
  # be a turn of phrase used twice, and counts only where it is expected.
  LONG = 120
  # How far from its neighbours a short run may stand when they themselves
  # changed places.
  NEARBY = 2000

  attr_reader :runs

  def initialize(old, new)
    @old = old
    @new = new
    @runs = trusted(find_runs)
  end

  # The run a passage that starts at the letter goes on in for longest.
  def from(position) = covering(position).max_by(&:old_end)

  # The run a passage that ends with the letter comes from the furthest back in.
  def upto(position) = covering(position).min_by(&:old_start)

  # The last run that ends before the letter and the first that starts after
  # it; where there is none, the start and the end of the text.
  def neighbours(position)
    [ @runs.select { |run| run.old_end <= position }.max_by(&:old_end) || Run.new(0, 0, 0),
      @runs.select { |run| run.old_start > position }.min_by(&:old_start) || Run.new(@old.bytesize, @new.bytesize, 0) ]
  end

  # How many of the letters first..last are in runs.
  def unchanged(first, last)
    reached = first
    @runs.sum do |run|
      from = [ run.old_start, reached ].max
      to = [ run.old_end, last + 1 ].min
      next 0 if to <= from

      reached = to
      to - from
    end
  end

  private

  def covering(position) = @runs.select { |run| run.cover?(position) }

  def find_runs
    start = common_after(0, 0)
    stop = common_before(@old.bytesize, @new.bytesize)
    runs = []
    runs << Run.new(0, 0, start) if start >= WINDOW
    runs.concat(runs_between(start, @old.bytesize - stop)) if start < @old.bytesize
    runs << Run.new(@old.bytesize - stop, @new.bytesize - stop, stop) if stop >= WINDOW
    runs.uniq.sort_by(&:old_start)
  end

  # The runs that begin among the letters first...stop of the old text.
  def runs_between(first, stop)
    runs = []
    places = nil
    while first + WINDOW <= stop
      places ||= places_in_new
      window = @old.byteslice(first, WINDOW)
      place = places[window]
      unless place && once?(window)
        first += 1
        next
      end

      back = common_before(first, place)
      run = Run.new(first - back, place - back, back + common_after(first, place))
      runs << run
      first = run.old_end
    end
    runs
  end

  # Every WINDOW-th piece of the new text, by its letters.
  def places_in_new
    (0..@new.bytesize - WINDOW).step(WINDOW).to_h { |at| [ @new.byteslice(at, WINDOW), at ] }
  end

  def once?(window) = @new.index(window, @new.index(window) + 1).nil?

  # How many letters from the two positions on are the same.
  def common_after(old, new)
    count_same([ @old.bytesize - old, @new.bytesize - new ].min) { |count| same?(old, new, count) }
  end

  # How many letters up to the two positions are the same.
  def common_before(old, new)
    count_same([ old, new ].min) { |count| same?(old - count, new - count, count) }
  end

  # The highest count up to +most+ the block is true for; it is true for every
  # lower one. Looks near the start first: most passages differ soon.
  def count_same(most)
    reach = WINDOW
    reach *= 4 while reach < most && yield(reach)
    different = (reach / 4..[ reach, most ].min).bsearch { |count| !yield(count) }
    different ? [ different - 1, 0 ].max : most
  end

  def same?(old, new, count) = @old.byteslice(old, count) == @new.byteslice(new, count)

  def trusted(runs)
    long = runs.select { |run| run.length >= LONG }
    return runs if long.empty?

    runs.select do |run|
      next true if run.length >= LONG

      before = long.reverse_each.find { |other| other.old_start < run.old_start }
      after = long.find { |other| other.old_start > run.old_start }
      expected?(run, before, after)
    end
  end

  def expected?(run, before, after)
    if before && after && before.new_start > after.new_start
      (run.new_start - before.new_end).abs <= NEARBY || (after.new_start - run.new_end).abs <= NEARBY
    else
      (before.nil? || run.new_start >= before.new_start) && (after.nil? || run.new_end <= after.new_end)
    end
  end
end
