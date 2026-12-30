#!/usr/bin/env node
/**
 * Convert ANSI text files (`tmux capture-pane -e`) to PNG images.
 * Usage: node ansi-to-png.js <input.txt> <output.png>
 *
 * Draws an SVG, including 16-color, 256-color and 24-bit foreground and
 * background colors, and rasterizes it with rsvg-convert.
 * Install deps: apt install librsvg2-bin
 */

const fs = require('fs');
const { execFileSync } = require('child_process');

const COLUMNS = Number(process.env.TERM_COLS || 120);
const CELL_W = 9;
const CELL_H = 18;
const DEFAULT_FG = '#d4d4d4';
const DEFAULT_BG = '#1e1e1e';
const ANSI = [
    '#000000', '#cd3131', '#0dbc79', '#e5e510', '#2472c8', '#bc3fbc', '#11a8cd', '#e5e5e5',
    '#666666', '#f14c4c', '#23d18b', '#f5f543', '#3b8eea', '#d670d6', '#29b8db', '#ffffff',
];

const hex = (r, g, b) => '#' + [r, g, b].map(v => (v & 255).toString(16).padStart(2, '0')).join('');

function color256(n) {
    if (n < 16) return ANSI[n];
    if (n >= 232) return hex(...Array(3).fill(8 + (n - 232) * 10));
    const level = v => (v === 0 ? 0 : 55 + v * 40);
    const i = n - 16;
    return hex(level(Math.floor(i / 36)), level(Math.floor(i / 6) % 6), level(i % 6));
}

const plain = () => ({ fg: null, bg: null, bold: false, reverse: false, underline: false });

function applySgr(style, params) {
    const codes = params === '' ? [0] : params.split(/[;:]/).map(Number);
    for (let i = 0; i < codes.length; i++) {
        const c = codes[i];
        if (c === 0) Object.assign(style, plain());
        else if (c === 1) style.bold = true;
        else if (c === 22) style.bold = false;
        else if (c === 4) style.underline = true;
        else if (c === 24) style.underline = false;
        else if (c === 7) style.reverse = true;
        else if (c === 27) style.reverse = false;
        else if (c >= 30 && c <= 37) style.fg = ANSI[c - 30];
        else if (c >= 90 && c <= 97) style.fg = ANSI[c - 82];
        else if (c >= 40 && c <= 47) style.bg = ANSI[c - 40];
        else if (c >= 100 && c <= 107) style.bg = ANSI[c - 92];
        else if (c === 39) style.fg = null;
        else if (c === 49) style.bg = null;
        else if (c === 38 || c === 48) {
            const key = c === 38 ? 'fg' : 'bg';
            if (codes[i + 1] === 2) {
                style[key] = hex(codes[i + 2], codes[i + 3], codes[i + 4]);
                i += 4;
            } else if (codes[i + 1] === 5) {
                style[key] = color256(codes[i + 2]);
                i += 2;
            }
        }
    }
}

const escapeXml = s => s.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');

function ansiToSvg(text) {
    const style = plain();
    const lines = text.replace(/\n$/, '').split('\n');
    const shapes = [];
    lines.forEach((line, row) => {
        let column = 0;
        // Odd elements are the parameters of an SGR escape sequence
        line.split(/\x1b\[([0-9;:]*)m/).forEach((part, index) => {
            if (index % 2 === 1) return applySgr(style, part);
            for (const char of part) {
                let fg = style.fg || DEFAULT_FG;
                let bg = style.bg || DEFAULT_BG;
                if (style.reverse) [fg, bg] = [bg, fg];
                const x = column * CELL_W;
                const y = row * CELL_H;
                if (bg !== DEFAULT_BG) {
                    shapes.push(`<rect x="${x}" y="${y}" width="${CELL_W}" height="${CELL_H}" fill="${bg}"/>`);
                }
                if (char !== ' ') {
                    const extra = (style.bold ? ' font-weight="bold"' : '') +
                        (style.underline ? ' text-decoration="underline"' : '');
                    shapes.push(`<text x="${x}" y="${y + 14}" fill="${fg}"${extra}>${escapeXml(char)}</text>`);
                }
                column += 1;
            }
        });
    });
    const width = COLUMNS * CELL_W;
    const height = lines.length * CELL_H;
    return `<svg xmlns="http://www.w3.org/2000/svg" width="${width}" height="${height}" ` +
        `font-family="DejaVu Sans Mono, monospace" font-size="15">` +
        `<rect width="100%" height="100%" fill="${DEFAULT_BG}"/>${shapes.join('')}</svg>`;
}

if (process.argv.length < 4) {
    console.error('Usage: node ansi-to-png.js <input.txt> <output.png>');
    process.exit(1);
}

const inputFile = process.argv[2];
const outputFile = process.argv[3];

if (!fs.existsSync(inputFile)) {
    console.error(`Error: Input file not found: ${inputFile}`);
    process.exit(1);
}

console.log(`Converting ${inputFile} -> ${outputFile}`);

const svgFile = outputFile.replace(/\.png$/, '') + '.svg';

try {
    fs.writeFileSync(svgFile, ansiToSvg(fs.readFileSync(inputFile, 'utf-8')));
    execFileSync('rsvg-convert', [svgFile, '-o', outputFile], { stdio: 'inherit' });
    console.log(`  Created PNG: ${outputFile}`);
} catch (error) {
    console.error(`Error converting file: ${error.message}`);
    process.exitCode = 1;
} finally {
    fs.rmSync(svgFile, { force: true });
}
