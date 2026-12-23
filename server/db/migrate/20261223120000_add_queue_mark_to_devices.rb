# The newest change this Kindle's probe was ever answered with, in unix
# seconds (see Device#queue_version): the answer never goes below it.
class AddQueueMarkToDevices < ActiveRecord::Migration[8.1]
  def change
    add_column :devices, :queue_mark, :integer, default: 0, null: false
  end
end
