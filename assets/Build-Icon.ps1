# EncBy Windows icon. Snap each edge to the target pixel grid before drawing.
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
$art = [xml](Get-Content -LiteralPath (Join-Path $PSScriptRoot 'encby.svg') -Raw)
$small = [xml](Get-Content -LiteralPath (Join-Path $PSScriptRoot 'encby-small.svg') -Raw)
$root = Split-Path -Parent $PSScriptRoot
$sizes = 16,20,24,32,40,48,64,128,256
$ico = [System.IO.MemoryStream]::new()
$writer = [System.IO.BinaryWriter]::new($ico)
$writer.Write([uint16]0)
$writer.Write([uint16]1)
$writer.Write([uint16]$sizes.Count)
$offset = 6 + 16 * $sizes.Count
$images = foreach ($size in $sizes) {
    $bitmap = [System.Drawing.Bitmap]::new($size, $size)
    $canvas = [System.Drawing.Graphics]::FromImage($bitmap)
    $stream = [System.IO.MemoryStream]::new()
    try {
        # The tray sprite has larger holes and fewer, more widely spaced bits.
        $sprite = if ($size -le 20) { $small } else { $art }
        $scale = $size / [double]($sprite.svg.viewBox.Split(' ')[2])
        foreach ($rect in $sprite.svg.rect) {
            $colour = [Drawing.ColorTranslator]::FromHtml($rect.fill)
            if ($rect.HasAttribute('opacity')) {
                $colour = [Drawing.Color]::FromArgb([int](255 * [double]$rect.opacity), $colour)
            }
            $brush = [Drawing.SolidBrush]::new($colour)
            try {
                $x = [int]$rect.x
                $y = [int]$rect.y
                $left = [int][Math]::Floor($x * $scale + 0.5)
                $top = [int][Math]::Floor($y * $scale + 0.5)
                $right = [int][Math]::Floor(($x + [int]$rect.width) * $scale + 0.5)
                $bottom = [int][Math]::Floor(($y + [int]$rect.height) * $scale + 0.5)
                if ($right -gt $left -and $bottom -gt $top) {
                    $canvas.FillRectangle($brush, $left, $top, ($right - $left), ($bottom - $top))
                }
            } finally { $brush.Dispose() }
        }
        $bitmap.Save($stream, [System.Drawing.Imaging.ImageFormat]::Png)
        $bytes = $stream.ToArray()
        $writer.Write([byte]($size % 256))
        $writer.Write([byte]($size % 256))
        $writer.Write([uint16]0)
        $writer.Write([uint16]1)
        $writer.Write([uint16]32)
        $writer.Write([uint32]$bytes.Length)
        $writer.Write([uint32]$offset)
        $offset += $bytes.Length
        ,$bytes
    } finally {
        $stream.Dispose()
        $canvas.Dispose()
        $bitmap.Dispose()
    }
}
foreach ($bytes in $images) { $writer.Write([byte[]]$bytes) }
$writer.Flush()
[IO.File]::WriteAllBytes((Join-Path $root 'icon.ico'), $ico.ToArray())
$writer.Dispose()
$ico.Dispose()
foreach ($name in 'icon.png','icon-small.png') {
    [IO.File]::WriteAllBytes((Join-Path $root $name), $images[-1])
}

