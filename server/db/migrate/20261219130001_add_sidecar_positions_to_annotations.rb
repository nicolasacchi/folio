# Sidecar-origin annotations carry text offsets (the same unit as
# reading_states.last_position), which are not Kindle "locations" — keep
# them in their own columns so location_start/location_end stay honest.
class AddSidecarPositionsToAnnotations < ActiveRecord::Migration[8.1]
  def change
    add_column :annotations, :position_start, :integer
    add_column :annotations, :position_end, :integer
  end
end
