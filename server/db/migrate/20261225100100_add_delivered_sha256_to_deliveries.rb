# The file a Kindle was last handed whole (its SHA-256). Until the Kindle says
# how far it was read, nothing else tells which version of the book it holds
# (see Reader::KindleText). NULL for what was handed out before.
class AddDeliveredSha256ToDeliveries < ActiveRecord::Migration[8.1]
  def change
    add_column :deliveries, :delivered_sha256, :string
  end
end
