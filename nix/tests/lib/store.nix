# A store that belongs to root, as on a real machine. On some hosts one user owns it, and berthd
# trusts no manifest that anybody but root could change.
{
  virtualisation = {
    useNixStoreImage = true;
    # In the image alone everybody could write to `/nix/store`. NixOS corrects that where it can.
    writableStore = true;
  };
}
