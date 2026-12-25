# The sentence a Kindle's note was typed in. A note has only a place, and its
# content is what was typed; the text the place counts in is kept for a while
# only (see Reader::KindleText.save_words).
class AddPassageToAnnotations < ActiveRecord::Migration[8.1]
  def change
    add_column :annotations, :passage, :text
  end
end
