# GET /api/v1/catalog/screen?k=&p=&q=&u=&rows=&choice= — any screen of the
# catalog, for the reader `u` names when it names one. `rows=9` asks for the
# longer pages of a Kindle that shows Folio in full screen (see
# KindleCatalog::PageSize), `choice=1` for the choice of whose notes are listed
# (see KindleCatalog::Notes).
class Api::V1::Catalog::ScreensController < Api::V1::Catalog::BaseController
  rescue_from KindleCatalog::NotFound do
    render_error "not_found", :not_found
  end

  rescue_from KindleCatalog::NotesOff do
    render_error "notes_off", :not_found
  end

  def show
    screen = KindleCatalog::Screen.call(device: current_device, audience: current_audience, key: string_param(:k),
                                        page: string_param(:p), query: string_param(:q),
                                        size: KindleCatalog::PageSize.for(string_param(:rows)),
                                        choosing: string_param(:choice) == "1")
    render json: screen
  end

  private

  # A parameter that is not a plain string (an array, a hash) counts as absent.
  def string_param(name)
    value = params[name]
    value.is_a?(String) ? value : nil
  end
end
