{ pkgs ? import <nixpkgs> { } }:

pkgs.mkShell {
  nativeBuildInputs = with pkgs; [
    rustup
    pkg-config # Native GUI
    trunk # Web
  ];

  # Native GUI
  buildInputs = with pkgs; [
    openssl
    webkitgtk_4_1
    gtk3
    xdotool
  ];
}
