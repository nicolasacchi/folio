# How many days after it arrived a book that a program sent leaves the Kindle by
# itself. Nil: it stays, like every book somebody sent by hand.
class AddKeepDaysToDeliveries < ActiveRecord::Migration[8.1]
  def change
    add_column :deliveries, :keep_days, :integer
  end
end
