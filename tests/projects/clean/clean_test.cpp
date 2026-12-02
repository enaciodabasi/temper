#include <array>
#include <span>

int sum(std::span<const int> values);

int main() {
    constexpr std::array values{1, 2, 3};
    return sum(values) == 6 ? 0 : 1;
}
