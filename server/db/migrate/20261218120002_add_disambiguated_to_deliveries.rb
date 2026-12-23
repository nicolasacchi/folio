# Whether a delivery's file name carries the " [<id>]" suffix. NULL means not
# decided yet: the decision is taken (and stored) the first time a name exists
# for the delivery (see Device#delivery_filenames) — for rows that predate this
# column that is the first manifest request after deploy, which freezes the
# names those books are advertised under today. From then on it is kept until
# the delivery is removed, so a name already on the Kindle never flips because
# another delivery was removed, re-sent or got its Kindle file later.
class AddDisambiguatedToDeliveries < ActiveRecord::Migration[8.1]
  def change
    add_column :deliveries, :disambiguated, :boolean
  end
end
