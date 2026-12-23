# Where a delivery was asked for ("web" or "kindle"), so the queue and device
# pages can say that a book was sent from the Kindle itself. Nullable: rows
# from before the column say nothing.
class AddRequestedViaToDeliveries < ActiveRecord::Migration[8.1]
  def change
    add_column :deliveries, :requested_via, :string
  end
end
