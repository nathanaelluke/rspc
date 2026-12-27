import { defineConfig } from "astro/config";
import starlight from "@astrojs/starlight";
import starlightLinksValidator from "starlight-links-validator";

// Code in the greys of rspc's own theme: brightness and weight, no colour.
const greys = (name, type, bg, fg, strong, soft, faint) => ({
    name,
    type,
    colors: { "editor.background": bg, "editor.foreground": fg },
    settings: [
        { settings: { background: bg, foreground: fg } },
        { scope: ["comment", "punctuation.definition.comment"], settings: { foreground: faint } },
        { scope: ["string", "constant"], settings: { foreground: soft } },
        {
            scope: ["entity.name", "support", "keyword", "storage", "variable.other.member"],
            settings: { foreground: strong },
        },
    ],
});

export default defineConfig({
    site: "https://nathanaelluke.github.io",
    base: "/rspc",
    trailingSlash: "always",
    integrations: [
        starlight({
            title: "rspc",
            plugins: [starlightLinksValidator()],
            sidebar: [
                "overview",
                "installation",
                "spotify-setup",
                "try-without-an-account",
                { label: "Configuration", items: [{ autogenerate: { directory: "configuration" } }] },
                { label: "Guides", items: [{ autogenerate: { directory: "guides" } }] },
                { label: "Reference", items: [{ autogenerate: { directory: "reference" } }] },
                "faq",
            ],
            social: [
                {
                    icon: "github",
                    label: "GitHub",
                    href: "https://github.com/nathanaelluke/rspc",
                },
            ],
            customCss: ["./src/styles/custom.css"],
            expressiveCode: {
                themes: [
                    greys("rspc-dark", "dark", "#1e1e1e", "#d4d4d4", "#ffffff", "#a8a8a8", "#858585"),
                    greys("rspc-light", "light", "#f5f5f5", "#3a3a3a", "#101010", "#595959", "#6e6e6e"),
                ],
                // Without this, shell examples get a window bar with three dots.
                defaultProps: { frame: "code" },
                frames: { removeCommentsWhenCopyingTerminalFrames: false },
                styleOverrides: { borderRadius: "0", codeFontSize: "0.875rem" },
            },
            components: {
                Hero: "./src/components/Hero.astro",
                Header: "./src/components/Header.astro",
                SocialIcons: "./src/components/GitHubLink.astro",
            },
        }),
    ],
});
