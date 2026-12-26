# The daemon acks an eviction after deleting the file on-device; the
# delivery row stays behind as history ("was on this device, removed"). A book
# that was sent again, or kept, while the daemon was deleting it goes there
# again.
class Api::V1::RemovalsController < Api::V1::BaseController
  def ack
    delivery = current_device.deliveries.find_by(id: params[:id])
    return render json: { error: "removal not found" }, status: :not_found unless delivery

    unless delivery.removed?
      delivery.evict_requested? ? delivery.mark_removed! : delivery.update!(delivered_at: nil)
    end
    render json: { ok: true }
  end
end
