# Decides whose the words are that were looked up on a Kindle and still wait
# (Library::Vocabulary): after an upload of them and after every pass. A job,
# because the bookmarks a pass brought are read by one too (ParseSidecarJob),
# queued on the same queue before this.
class SettleKindleLookupsJob < ApplicationJob
  queue_as :default

  def self.request(device)
    perform_later(device.id) if KindleLookup.waiting.exists?(device_id: device.id)
  end

  def perform(device_id)
    device = Device.find_by(id: device_id)
    Library::Vocabulary.settle(device) if device
  end
end
