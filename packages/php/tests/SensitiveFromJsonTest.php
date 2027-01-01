<?php

declare(strict_types=1);

use Crawlberg\BrowserConfig;
use Crawlberg\CrawlConfig;
use PHPUnit\Framework\Attributes\DataProvider;
use PHPUnit\Framework\TestCase;

final class SensitiveFromJsonTest extends TestCase
{
    private const SECRET = 'Bearer mistyped-secret-token';

    /** @return array<string, array{class-string, string}> */
    public static function mistypedSecrets(): array
    {
        $header = 'Authorization: ' . self::SECRET;

        return [
            'list given as a string' => [BrowserConfig::class, '{"endpointHeaders":"' . $header . '"}'],
            'nested in the crawl config' => [CrawlConfig::class, '{"browser":{"endpointHeaders":"' . $header . '"}}'],
        ];
    }

    #[DataProvider('mistypedSecrets')]
    public function testFromJsonErrorDoesNotQuoteTheSecret(string $class, string $json): void
    {
        $message = null;
        try {
            $class::from_json($json);
        } catch (\Exception $caught) {
            $message = $caught->getMessage();
        }

        self::assertNotNull($message, 'A mistyped field must be refused');
        self::assertStringContainsString('invalid JSON for', $message);
        self::assertStringNotContainsString(self::SECRET, $message);
    }
}
