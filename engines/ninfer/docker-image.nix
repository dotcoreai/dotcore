# One ninfer release's image: upstream publishes only source, and its own Dockerfile builds the image
# at the commit the release's pin folder names. See AGENTS.md for the pin's constraints.
release:
{ fetchFromGitHub, lib }:

let
  pins = lib.importJSON (release + "/docker-image.pins.json");
in
{
  dockerfile = {
    context = fetchFromGitHub {
      owner = "Neroued";
      repo = "ninfer";
      inherit (pins) rev hash;
    };
    # Compiled only for the GB202 chip (sm_120a) of the RTX 5090 and RTX PRO 6000.
    platforms = [ "linux/amd64" ];
    records = release + "/docker-image.stored.json";
  };
}
